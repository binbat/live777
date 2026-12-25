use std::{collections::HashMap, env, net::SocketAddr, str::FromStr};

use iceserver::IceServer;
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct Config {
    #[cfg(feature = "usage")]
    #[serde(default)]
    pub usage: crate::usage::Config,
    #[serde(default)]
    pub http: Http,
    /// STUN/TURN servers advertised to WHIP/WHEP clients via
    /// `Link: ...; rel="ice-server"` response headers and used by outgoing
    /// peers (e.g. WHEP pull sources). Empty by default — nothing is
    /// advertised and only host candidates are gathered, so an unconfigured
    /// server stays fully on the LAN. Add entries only for internet-facing
    /// deployments. Server-side sessions ignore this list while
    /// `webrtc.ice_lite` is on (the default).
    #[serde(default)]
    pub ice_servers: Vec<IceServer>,
    #[serde(default)]
    pub auth: Auth,
    #[serde(default)]
    pub log: Log,
    #[serde(default)]
    pub strategy: api::strategy::Strategy,

    #[serde(default)]
    pub hooks: HooksConfig,

    #[serde(default)]
    pub sdp: Sdp,

    #[serde(default)]
    pub webrtc: WebRtc,

    #[cfg(feature = "net4mqtt")]
    #[serde(default)]
    pub net4mqtt: Option<Net4mqtt>,

    #[cfg(feature = "recorder")]
    #[serde(default)]
    pub recorder: RecorderConfig,

    #[cfg(feature = "rtsp")]
    #[serde(default)]
    pub rtsp: RtspConfig,

    #[serde(default)]
    pub stream: StreamConfig,
}

#[cfg(feature = "net4mqtt")]
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct Net4mqtt {
    #[serde(default)]
    pub mqtt_url: String,
    #[serde(default)]
    pub alias: String,
}

#[cfg(feature = "net4mqtt")]
impl Net4mqtt {
    pub fn validate(&mut self) {
        self.mqtt_url = self.mqtt_url.replace("{alias}", &self.alias)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Http {
    #[serde(default = "default_http_listen")]
    pub listen: SocketAddr,
    /// CORS allowed origins: empty (default) disables CORS, `["*"]` allows
    /// any origin, otherwise only the listed origins are allowed.
    #[serde(default)]
    pub cors: api::cors::Cors,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Auth {
    #[serde(default)]
    pub secret: String,
    #[serde(default)]
    pub tokens: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Log {
    #[serde(default = "default_log_level")]
    pub level: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Sdp {
    /// Only allow these video codecs in SDP negotiation, e.g. ["H264"].
    /// Empty means no restriction.
    /// Available: VP8, VP9, H264, H265, AV1
    #[serde(default)]
    pub video_codecs: Vec<String>,
    /// Only allow these audio codecs in SDP negotiation, e.g. ["OPUS"].
    /// Empty means no restriction.
    /// Available: OPUS, G722, PCMU, PCMA
    #[serde(default)]
    pub audio_codecs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebRtc {
    /// Local bind addresses used by WebRTC ICE host candidates, formatted as
    /// `[udp://|tcp://](<ip>:<port>|auto)` (bare address or `"auto"` defaults
    /// to UDP).
    ///
    /// - `"udp://auto"` or port `0` (e.g. `["udp://127.0.0.1:0"]`): each session
    ///   binds its own ephemeral socket/listener.
    /// - Fixed non-zero port (e.g. `["udp://0.0.0.0:8189"]`,
    ///   `["tcp://0.0.0.0:8189"]`): binds one shared `UdpMuxDefault` /
    ///   `TcpMuxDefault` at startup and multiplexes every server-side WHIP/WHEP
    ///   session over it by ICE ufrag (single-port mode). UDP and TCP can
    ///   share the same port number. UDP-muxed sessions gather host candidates
    ///   only, so `[[ice_servers]]` do not apply to them.
    /// - TCP-only (no `udp://` entries, e.g. `["tcp://0.0.0.0:8189"]`): disables
    ///   UDP and serves passive ICE-TCP host candidates only.
    #[serde(default = "default_webrtc_ice_addrs", alias = "ice_udp_addrs")]
    pub ice_addrs: Vec<String>,
    /// Run server-side WebRTC sessions as an ICE Lite agent (RFC 8445
    /// section 2.7), as required of WHIP/WHEP endpoints by RFC 9725 and
    /// draft-ietf-wish-whep: answer with `a=ice-lite`, only respond to
    /// connectivity checks, never initiate them, so trickled client candidates
    /// the server cannot use (browser mDNS `*.local`) no longer break
    /// session setup. Lite agents gather host candidates only, so
    /// `[[ice_servers]]` are not used by server-side sessions in this mode;
    /// set this to false if the server itself is behind NAT and needs
    /// srflx/relay candidates, or if a peer requires a full-ICE server.
    #[serde(default = "default_webrtc_ice_lite")]
    pub ice_lite: bool,
    /// External 1:1 NAT IP mappings (e.g. cloud EIPs) passed to
    /// `SettingEngineBuilder::with_nat_1to1_ips`, formatted as
    /// `<external-ip>` or `<external-ip>/<local-ip>`. Applies to server-side
    /// WHIP/WHEP sessions, outgoing cascade legs, and configured `whep://`
    /// sources. In `"host"`
    /// mode matching local addresses (including loopback and other interfaces
    /// under wildcard `<external-ip>`) are replaced everywhere, so peers on an
    /// internal network must hairpin via NAT; prefer `<external-ip>/<local-ip>`
    /// or `"srflx"` for mixed internal/external reachability.
    #[serde(default)]
    pub ice_external_ips: Vec<String>,
    /// ICE candidate type emitted for `ice_external_ips` (`"host"` or `"srflx"`).
    /// Defaults to `"host"` (works with `ice_lite = true`, maps UDP and passive
    /// ICE-TCP). `"srflx"` keeps local `typ host` and appends UDP `typ srflx`,
    /// requiring `ice_lite = false` and an enabled UDP ICE transport.
    #[serde(default)]
    pub ice_external_ip_type: api::webrtc::IceExternalIpType,
}

fn default_webrtc_ice_addrs() -> Vec<String> {
    vec![api::webrtc::DEFAULT_WEBRTC_ICE_ADDR.to_string()]
}

fn default_webrtc_ice_lite() -> bool {
    true
}

impl Default for WebRtc {
    fn default() -> Self {
        Self {
            ice_addrs: default_webrtc_ice_addrs(),
            ice_lite: default_webrtc_ice_lite(),
            ice_external_ips: Vec::new(),
            ice_external_ip_type: api::webrtc::IceExternalIpType::default(),
        }
    }
}

fn default_http_listen() -> SocketAddr {
    SocketAddr::from_str(&format!(
        "0.0.0.0:{}",
        env::var("PORT").unwrap_or(String::from("7777"))
    ))
    .expect("invalid listen address")
}

impl Default for Http {
    fn default() -> Self {
        Self {
            listen: default_http_listen(),
            cors: Default::default(),
        }
    }
}

impl Default for Log {
    fn default() -> Self {
        Self {
            level: default_log_level(),
        }
    }
}

pub const DEFAULT_CABLE_CAPACITY: usize = 1024;

fn default_cable_create() -> bool {
    true
}

fn default_cable_capacity() -> usize {
    DEFAULT_CABLE_CAPACITY
}

/// A declared datachannel cable of a stream: a named, bidirectional message
/// pipe joining every peer channel created with the same label — the
/// publisher's and any subscriber's alike.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CableConfig {
    /// Cable identity: peer channels created with this label join this cable.
    pub label: String,
    /// `ordered` of the server-created channel; unset means the WebRTC
    /// default (ordered and reliable). Irrelevant for `create = false`
    /// cables: there each endpoint's own channel parameters apply per leg —
    /// a cable is SFU-bridged, not end-to-end, so the two legs may
    /// legitimately differ.
    #[serde(default)]
    pub ordered: Option<bool>,
    /// Partial reliability by retransmission count; mutually exclusive with
    /// `max_packet_life_time`. Unset (with it unset) means fully reliable.
    #[serde(default)]
    pub max_retransmits: Option<u16>,
    /// Partial reliability by retransmission lifetime (ms); mutually
    /// exclusive with `max_retransmits`.
    #[serde(default)]
    pub max_packet_life_time: Option<u16>,
    /// Sub-protocol of the server-created channel. Empty by default.
    #[serde(default)]
    pub protocol: String,
    /// Whether live777 creates this cable's channel on every session (the
    /// parameters above take effect on the server-created channel; browsers
    /// mirror them to both directions). When false, live777 only routes by
    /// label and each endpoint creates its own channel with its own
    /// parameters.
    #[serde(default = "default_cable_create")]
    pub create: bool,
    /// Broadcast capacity of the cable's two direction buses, in messages.
    #[serde(default = "default_cable_capacity")]
    pub capacity: usize,
}

impl CableConfig {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            ordered: None,
            max_retransmits: None,
            max_packet_life_time: None,
            protocol: String::new(),
            create: default_cable_create(),
            capacity: default_cable_capacity(),
        }
    }
}

/// One datachannel UDP endpoint, resolved from a `udp://` source/target URL.
///
/// The URL's authority is the local bind (`listen`, UDP -> cable injection)
/// and the `host`/`port` query pair is the fixed destination (`target`,
/// cable -> UDP export):
///
/// ```text
/// udp://<listen_host>:<listen_port>[?host=<target_host>&port=<target_port>]
/// ```
///
/// Both halves are optional but at least one must be present:
/// `udp://0.0.0.0:8891` is inject-only, `udp://?host=127.0.0.1&port=8890`
/// is export-only, and the full form is bidirectional. An omitted `target`
/// means reply-to-sender: the bridge sends back to the last inbound source
/// address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DcUdpEndpoint {
    /// Local UDP socket address to bind for inbound packets (UDP -> cable).
    pub listen: Option<std::net::SocketAddr>,
    /// UDP destination for cable messages (cable -> UDP).
    pub target: Option<std::net::SocketAddr>,
}

impl DcUdpEndpoint {
    pub fn parse(url: &str) -> anyhow::Result<Self> {
        let rest = url
            .strip_prefix("udp://")
            .ok_or_else(|| anyhow::anyhow!("dc endpoint must use udp:// scheme, got {url}"))?;

        // Split authority (listen) from query (target).
        let (authority, query) = match rest.split_once('?') {
            Some((a, q)) => (a, Some(q)),
            None => (rest, None),
        };

        // Authority = listen; empty means export-only (no listen).
        let listen = if authority.is_empty() {
            None
        } else {
            Some(authority.parse::<std::net::SocketAddr>().map_err(|e| {
                anyhow::anyhow!("invalid dc listen address '{authority}' in {url}: {e}")
            })?)
        };

        // Query = target host/port pair.
        let mut target = None;
        if let Some(query) = query {
            let mut host: Option<&str> = None;
            let mut port: Option<u16> = None;
            for pair in query.split('&') {
                let (key, value) = pair.split_once('=').ok_or_else(|| {
                    anyhow::anyhow!("invalid dc endpoint query '{pair}' in {url}")
                })?;
                match key {
                    "host" => host = Some(value),
                    "port" => {
                        port = Some(value.parse().map_err(|e| {
                            anyhow::anyhow!("invalid dc target port '{value}' in {url}: {e}")
                        })?)
                    }
                    other => {
                        anyhow::bail!("unknown dc endpoint query parameter '{other}' in {url}")
                    }
                }
            }
            match (host, port) {
                (Some(host), Some(port)) => {
                    let host = bracket_ipv6(host);
                    target = Some(
                        format!("{host}:{port}")
                            .parse::<std::net::SocketAddr>()
                            .map_err(|e| {
                                anyhow::anyhow!("invalid dc target address in {url}: {e}")
                            })?,
                    );
                }
                (None, None) => {}
                _ => anyhow::bail!("dc endpoint target host and port must be set together: {url}"),
            }
        }

        if listen.is_none() && target.is_none() {
            anyhow::bail!("dc endpoint needs at least one of listen or target: {url}");
        }
        Ok(Self { listen, target })
    }
}

/// Wrap a bare IPv6 host in brackets so it composes into a `host:port`
/// socket address.
fn bracket_ipv6(host: &str) -> String {
    if host.starts_with('[') {
        host.to_string()
    } else if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

/// One datachannel endpoint declared on a source/target: the cable it joins
/// plus its UDP address. A source/target may declare several, so a single
/// logical endpoint (e.g. a flight controller) can feed multiple cables.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CableEndpoint {
    /// Cable label this endpoint joins; must be declared in
    /// `[[stream.<name>.cables]]`.
    pub label: String,
    /// UDP endpoint URL: `udp://<listen>?host=<target>&port=<port>`.
    pub url: String,
}

/// Validate a cable endpoint: label non-empty, url parses as a DC endpoint.
fn validate_cable_endpoint(ep: &CableEndpoint) -> anyhow::Result<()> {
    if ep.label.trim().is_empty() {
        anyhow::bail!("cable endpoint label cannot be empty");
    }
    DcUdpEndpoint::parse(&ep.url)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ice_servers_default_to_empty() {
        // LAN-only out of the box: an omitted key must not pull in a public
        // STUN server, and an explicit empty list stays empty.
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.ice_servers.is_empty());
        let cfg: Config = toml::from_str("ice_servers = []").unwrap();
        assert!(cfg.ice_servers.is_empty());
    }

    #[test]
    fn webrtc_addrs_accept_fixed_port_and_ephemeral_configs() {
        let cfg: Config = toml::from_str(
            r#"
[webrtc]
ice_addrs = ["udp://0.0.0.0:8189", "tcp://0.0.0.0:8189"]
"#,
        )
        .unwrap();
        cfg.validate().unwrap();
        assert_eq!(
            cfg.webrtc.ice_addrs,
            vec!["udp://0.0.0.0:8189", "tcp://0.0.0.0:8189"]
        );

        let cfg: Config = toml::from_str(
            r#"
[webrtc]
ice_addrs = ["tcp://0.0.0.0:8189"]
"#,
        )
        .unwrap();
        cfg.validate().unwrap();

        let cfg: Config = toml::from_str(
            r#"
[webrtc]
ice_addrs = ["auto", "tcp://127.0.0.1:0"]
"#,
        )
        .unwrap();
        cfg.validate().unwrap();
    }

    #[test]
    fn webrtc_addrs_validate_rejects_invalid_multiple_and_mixed_mux_addrs() {
        for raw in [
            r#"[webrtc]
ice_addrs = ["http://127.0.0.1:8189"]"#,
            r#"[webrtc]
ice_addrs = [":8189"]"#,
            r#"[webrtc]
ice_addrs = ["8189"]"#,
            r#"[webrtc]
ice_addrs = ["not-an-addr"]"#,
            r#"[webrtc]
ice_addrs = ["udp://0.0.0.0:8189", "udp://0.0.0.0:8190"]"#,
            r#"[webrtc]
ice_addrs = ["udp://0.0.0.0:8189", "auto"]"#,
            r#"[webrtc]
ice_addrs = ["tcp://bad"]"#,
            r#"[webrtc]
ice_addrs = ["tcp://0.0.0.0:8189", "tcp://127.0.0.1:0"]"#,
        ] {
            let cfg: Config = toml::from_str(raw).unwrap();
            assert!(
                cfg.validate().is_err(),
                "expected Config::validate() to reject invalid ICE addrs:\n{raw}"
            );
        }
    }

    #[test]
    fn test_dc_udp_endpoint_ipv4() {
        let e = DcUdpEndpoint::parse("udp://0.0.0.0:7774?host=127.0.0.1&port=1234").unwrap();
        assert_eq!(e.listen.unwrap().to_string(), "0.0.0.0:7774");
        assert_eq!(e.target.unwrap().to_string(), "127.0.0.1:1234");
    }

    #[test]
    fn test_dc_udp_endpoint_ipv6_inject_only() {
        let e = DcUdpEndpoint::parse("udp://[::]:7774").unwrap();
        assert_eq!(e.listen.unwrap().to_string(), "[::]:7774");
        assert!(e.target.is_none());
    }

    #[test]
    fn test_dc_udp_endpoint_export_only() {
        let e = DcUdpEndpoint::parse("udp://?host=127.0.0.1&port=1234").unwrap();
        assert!(e.listen.is_none());
        assert_eq!(e.target.unwrap().to_string(), "127.0.0.1:1234");
    }

    #[test]
    fn test_cable_config_defaults() {
        let c: CableConfig = toml::from_str(r#"label = "control""#).unwrap();
        assert_eq!(c.label, "control");
        assert_eq!(c.ordered, None);
        assert!(c.create);
        assert_eq!(c.capacity, DEFAULT_CABLE_CAPACITY);
        assert!(c.max_retransmits.is_none());
        assert!(c.max_packet_life_time.is_none());
        assert!(c.protocol.is_empty());
    }

    #[test]
    #[cfg(feature = "native-source")]
    fn test_stream_entry_roundtrip() {
        let entry: StreamEntry = toml::from_str(
            r#"
            [[sources]]
            [sources.capture]
            backend = "libcamera"
            device = "0"
            width = 640
            height = 480
            fps = 30
            pixel_format = "yuv420"
            [sources.encoder]
            backend = "v4l2-m2m"
            codec = "h264"
            bitrate = 1000000
            profile = "baseline"
            level = "3.1"
            gop = 60

            [strategy]
            auto_create_whip = false
            "#,
        )
        .unwrap();

        assert_eq!(entry.sources.len(), 1);
        let source = entry.sources.first().unwrap();
        assert!(source.capture.is_some());
        let capture = source.capture.as_ref().unwrap();
        assert_eq!(capture.backend, "libcamera");
        assert_eq!(capture.device.as_deref(), Some("0"));
        assert_eq!(source.encoder.as_ref().unwrap().profile, "baseline");
        assert_eq!(
            source.encoder.as_ref().unwrap().level.as_deref(),
            Some("3.1")
        );

        let strategy = entry.strategy.as_ref().unwrap();
        assert!(!strategy.auto_create_whip);
    }

    #[test]
    #[cfg(feature = "native-source")]
    fn test_stream_entry_source_tiers() {
        let entry: StreamEntry = toml::from_str(
            r#"
            [[sources]]
            [sources.capture]
            backend = "v4l2"
            device = "/dev/video11"
            width = 1920
            height = 1080
            fps = 30
            pixel_format = "nv12"
            [sources.encoder]
            backend = "rkmpp"
            codec = "h264"
            bitrate = 4000000
            profile = "640028"
            gop = 60
            adaptive = { min_bitrate = 300000 }

            [[sources.tiers]]
            name = "low"
            encoder = { bitrate = 600000 }
            [[sources.tiers]]
            name = "mid"
            capture = { width = 1280, height = 720, fps = 15 }
            "#,
        )
        .unwrap();

        let source = entry.sources.first().unwrap();
        assert_eq!(source.tiers.len(), 2);
        assert_eq!(source.tiers[0].name, "low");
        assert_eq!(source.tiers[0].encoder.bitrate, Some(600_000));
        assert_eq!(source.tiers[1].name, "mid");
        assert_eq!(source.tiers[1].capture.width, Some(1280));

        // The spec built from this config must pass validation and carry
        // the tiers through.
        let spec = source.to_spec("cam").unwrap();
        assert!(spec.validate().is_ok());
        assert_eq!(spec.tiers.len(), 2);
        assert!(spec.encoder.as_ref().unwrap().adaptive.is_some());
    }

    #[test]
    #[cfg(feature = "encoder-opus")]
    fn test_stream_entry_audio_only_source() {
        let entry: StreamEntry = toml::from_str(
            r#"
            [[sources]]
            [sources.audio_capture]
            backend = "sine"
            [sources.audio_encoder]
            codec = "opus"
            bitrate = 48000
            "#,
        )
        .unwrap();

        let source = entry.sources.first().unwrap();
        assert!(source.capture.is_none());
        assert!(source.audio_capture.is_some());
        assert!(source.validate().is_ok());

        // An audio-only config must produce a spec that validates.
        let spec = source.to_spec("mic").unwrap();
        assert!(spec.capture.is_none());
        assert!(spec.audio_encoder.is_some());
        assert!(spec.validate().is_ok());
        assert!(spec.to_native_params().unwrap().is_none());
        assert!(spec.to_audio_params().is_some());
    }

    #[test]
    #[cfg(feature = "native-source")]
    fn test_source_config_half_audio_leg_rejected() {
        let entry: StreamEntry = toml::from_str(
            r#"
            [[sources]]
            [sources.audio_capture]
            backend = "sine"
            "#,
        )
        .unwrap();
        let source = entry.sources.first().unwrap();
        assert!(source.validate().is_err());
        // A half-leg never produces a spec either.
        assert!(source.to_spec("mic").is_none());
    }

    #[test]
    #[cfg(feature = "native-source")]
    fn test_stream_entry_mock_capture_source() {
        // The mock capture backend (issue #519) opens no device, so a
        // config without `device` must validate end to end.
        let entry: StreamEntry = toml::from_str(
            r#"
            [[sources]]
            [sources.capture]
            backend = "mock"
            width = 1280
            height = 720
            fps = 30
            pixel_format = "nv12"
            pattern = "snow"
            [sources.encoder]
            backend = "v4l2-m2m"
            codec = "h264"
            bitrate = 2000000
            profile = "42001f"
            "#,
        )
        .unwrap();
        let source = entry.sources.first().unwrap();
        assert_eq!(source.capture.as_ref().unwrap().backend, "mock");
        assert_eq!(source.capture.as_ref().unwrap().device, None);
        assert_eq!(
            source.capture.as_ref().unwrap().pattern.as_deref(),
            Some("snow")
        );
        assert!(source.validate().is_ok());
        let spec = source.to_spec("encoder-test").unwrap();
        assert!(spec.validate().is_ok());

        // The mock backend generates NV12 only; anything else is rejected.
        let entry: StreamEntry = toml::from_str(
            r#"
            [[sources]]
            [sources.capture]
            backend = "mock"
            width = 1280
            height = 720
            fps = 30
            pixel_format = "yuyv"
            [sources.encoder]
            backend = "v4l2-m2m"
            codec = "h264"
            bitrate = 2000000
            profile = "42001f"
            "#,
        )
        .unwrap();
        let source = entry.sources.first().unwrap();
        assert!(source.validate().is_err());
        assert!(source.to_spec("encoder-test").unwrap().validate().is_err());
    }

    #[test]
    #[cfg(feature = "native-source")]
    fn test_stream_entry_isp_mpp_online_validation() {
        let valid: StreamEntry = toml::from_str(
            r#"
            [[sources]]
            [sources.capture]
            backend = "isp-mpp"
            device = "/dev/video0"
            width = 1280
            height = 720
            fps = 60
            pixel_format = "nv12"
            ve_online = true
            [sources.encoder]
            backend = "cedar"
            codec = "h265"
            bitrate = 2000000
            profile = "main"
            online_channel = true
            "#,
        )
        .unwrap();
        assert!(valid.sources[0].validate().is_ok());

        // Mismatched online_channel without ve_online must fail SourceConfig::validate()
        let invalid: StreamEntry = toml::from_str(
            r#"
            [[sources]]
            [sources.capture]
            backend = "isp-mpp"
            device = "/dev/video0"
            width = 1280
            height = 720
            fps = 60
            pixel_format = "nv12"
            ve_online = false
            [sources.encoder]
            backend = "cedar"
            codec = "h265"
            bitrate = 2000000
            profile = "main"
            online_channel = true
            "#,
        )
        .unwrap();
        assert!(invalid.sources[0].validate().is_err());
    }

    fn url_source(url: &str, multicast_interface: Option<&str>) -> SourceConfig {
        SourceConfig {
            url: Some(url.to_string()),
            cables: vec![],
            multicast_interface: multicast_interface.map(str::to_string),
            #[cfg(feature = "native-source")]
            capture: None,
            #[cfg(feature = "native-source")]
            encoder: None,
            #[cfg(feature = "native-source")]
            audio_capture: None,
            #[cfg(feature = "native-source")]
            audio_encoder: None,
            #[cfg(feature = "native-source")]
            output: Default::default(),
            #[cfg(feature = "native-source")]
            tiers: Vec::new(),
        }
    }

    #[test]
    fn multicast_interface_accepts_address_index_and_name() {
        for iface in [
            "192.168.123.11",
            "0.0.0.0",
            "2",
            "eth0",
            "vlan.100",
            "br-lan",
        ] {
            let cfg = url_source("/etc/live777/cam.sdp", Some(iface));
            assert!(cfg.validate().is_ok(), "'{iface}' must validate");
        }
    }

    #[test]
    fn multicast_interface_rejects_garbage() {
        for iface in [
            "not an ip",
            "99999999999999999999999",
            "way-too-long-interface-name",
        ] {
            let cfg = url_source("/etc/live777/cam.sdp", Some(iface));
            assert!(cfg.validate().is_err(), "'{iface}' must not validate");
        }
    }

    #[test]
    fn multicast_interface_warns_but_validates_for_non_sdp_sources() {
        // Set on an RTSP source it is ignored (only SDP file sources join
        // multicast groups), but it is not a config error.
        let cfg = url_source("rtsp://192.168.1.100:554/stream", Some("192.168.123.11"));
        assert!(cfg.validate().is_ok());
    }
}

#[cfg(test)]
mod webrtc_tests {
    use super::*;

    #[test]
    fn deserializes_webrtc_ice_addrs_config() {
        let cfg: Config = toml::from_str(
            r#"
            [webrtc]
            ice_addrs = ["udp://127.0.0.1:0"]
            "#,
        )
        .unwrap();

        assert_eq!(cfg.webrtc.ice_addrs, vec!["udp://127.0.0.1:0"]);

        // Legacy `ice_udp_addrs` key still deserializes into `ice_addrs`.
        let legacy: Config = toml::from_str(
            r#"
            [webrtc]
            ice_udp_addrs = ["127.0.0.1:0"]
            "#,
        )
        .unwrap();

        assert_eq!(legacy.webrtc.ice_addrs, vec!["127.0.0.1:0"]);
    }

    #[test]
    fn webrtc_ice_lite_defaults_to_true() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.webrtc.ice_lite);

        let cfg: Config = toml::from_str("[webrtc]\nice_lite = false\n").unwrap();
        assert!(!cfg.webrtc.ice_lite);
    }

    #[test]
    fn webrtc_ice_external_ips_defaults_and_validation() {
        let defaults: Config = toml::from_str("").unwrap();
        assert!(defaults.webrtc.ice_external_ips.is_empty());
        assert_eq!(
            defaults.webrtc.ice_external_ip_type,
            api::webrtc::IceExternalIpType::Host
        );
        defaults.validate().unwrap();

        let host_lite: Config = toml::from_str(
            r#"
            [webrtc]
            ice_external_ips = ["139.155.152.145"]
            "#,
        )
        .unwrap();
        assert!(host_lite.webrtc.ice_lite);
        assert_eq!(
            host_lite.webrtc.ice_external_ip_type,
            api::webrtc::IceExternalIpType::Host
        );
        host_lite.validate().unwrap();

        let srflx_full_ice: Config = toml::from_str(
            r#"
            [webrtc]
            ice_lite = false
            ice_external_ips = ["139.155.152.145"]
            ice_external_ip_type = "srflx"
            "#,
        )
        .unwrap();
        assert_eq!(
            srflx_full_ice.webrtc.ice_external_ip_type,
            api::webrtc::IceExternalIpType::Srflx
        );
        srflx_full_ice.validate().unwrap();

        let srflx_with_lite: Config = toml::from_str(
            r#"
            [webrtc]
            ice_lite = true
            ice_external_ips = ["139.155.152.145"]
            ice_external_ip_type = "srflx"
            "#,
        )
        .unwrap();
        let err = srflx_with_lite.validate().unwrap_err().to_string();
        assert!(err.contains("ice_lite = false"), "unexpected error: {err}");

        let srflx_tcp_only: Config = toml::from_str(
            r#"
            [webrtc]
            ice_lite = false
            ice_addrs = ["tcp://0.0.0.0:8189"]
            ice_external_ips = ["139.155.152.145"]
            ice_external_ip_type = "srflx"
            "#,
        )
        .unwrap();
        let err = srflx_tcp_only.validate().unwrap_err().to_string();
        assert!(err.contains("udp://"), "unexpected error: {err}");
    }
}

#[cfg(test)]
mod hook_tests {
    use super::*;

    #[test]
    fn deserializes_global_and_per_stream_hooks() {
        let cfg: Config = toml::from_str(
            r#"
            [hooks]
            timeout_ms = 3000
            on_error = "continue"
            on_stream_created = ["/global/up.sh"]
            on_stream_deleted = ["/global/down.sh", "/global/down2.sh"]

            [stream.cam1.hooks]
            on_stream_created = ["/per-stream/up.sh"]
            "#,
        )
        .unwrap();

        assert_eq!(cfg.hooks.timeout_ms, 3000);
        assert_eq!(cfg.hooks.on_error, OnError::Continue);
        assert_eq!(cfg.hooks.hooks.on_stream_created, ["/global/up.sh"]);
        assert_eq!(
            cfg.hooks.hooks.on_stream_deleted,
            ["/global/down.sh", "/global/down2.sh"]
        );
        let entry = cfg.stream.streams.get("cam1").unwrap();
        assert_eq!(entry.hooks.on_stream_created, ["/per-stream/up.sh"]);
        assert!(entry.hooks.on_stream_deleted.is_empty());
    }

    #[test]
    fn hooks_default_to_disabled_with_sane_policy() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.hooks.timeout_ms, 5000);
        assert_eq!(cfg.hooks.on_error, OnError::Stop);
        assert!(cfg.hooks.hooks.on_stream_created.is_empty());
        assert!(cfg.hooks.hooks.on_stream_deleted.is_empty());
    }

    #[test]
    fn zero_timeout_disables_the_timeout() {
        let cfg: Config = toml::from_str("[hooks]\ntimeout_ms = 0\n").unwrap();
        assert_eq!(cfg.hooks.timeout_ms, 0);
    }
}

fn default_log_level() -> String {
    env::var("LOG_LEVEL").unwrap_or_else(|_| {
        if cfg!(debug_assertions) {
            "debug".to_string()
        } else {
            "info".to_string()
        }
    })
}

impl Config {
    pub fn validate(&self) -> anyhow::Result<()> {
        self.http
            .cors
            .validate()
            .map_err(|e| anyhow::anyhow!("http.cors error: {e}"))?;

        api::webrtc::validate_webrtc_ice_addrs(&self.webrtc.ice_addrs)
            .map_err(|e| anyhow::anyhow!("webrtc.ice_addrs error: {e}"))?;

        let external_ips =
            api::webrtc::normalize_webrtc_ice_external_ips(&self.webrtc.ice_external_ips)
                .map_err(|e| anyhow::anyhow!("webrtc.ice_external_ips error: {e}"))?;
        if !external_ips.is_empty()
            && self.webrtc.ice_external_ip_type == api::webrtc::IceExternalIpType::Srflx
        {
            if self.webrtc.ice_lite {
                anyhow::bail!(
                    "webrtc.ice_external_ip_type = \"srflx\" requires webrtc.ice_lite = false \
                     (ICE Lite agents gather host candidates only)"
                );
            }
            if !api::webrtc::webrtc_ice_addrs_has_udp(&self.webrtc.ice_addrs)
                .map_err(|e| anyhow::anyhow!("webrtc.ice_addrs error: {e}"))?
            {
                anyhow::bail!(
                    "webrtc.ice_external_ip_type = \"srflx\" requires at least one udp:// address \
                     in webrtc.ice_addrs (srflx 1:1 NAT mapping applies to UDP candidates only)"
                );
            }
        }

        for ice_server in self.ice_servers.iter() {
            ice_server
                .validate()
                .map_err(|e| anyhow::anyhow!(format!("ice_server error : {}", e)))?;
        }

        #[cfg(feature = "source")]
        for (stream_id, entry) in &self.stream.streams {
            for source in &entry.sources {
                source.validate().map_err(|e| {
                    anyhow::anyhow!("stream[{}] source config error: {}", stream_id, e)
                })?;
            }
        }

        for (stream_id, entry) in &self.stream.streams {
            let mut seen_labels = std::collections::HashSet::new();
            for cable in &entry.cables {
                if cable.label.trim().is_empty() {
                    anyhow::bail!("stream[{}] cable label cannot be empty", stream_id);
                }
                if !seen_labels.insert(cable.label.as_str()) {
                    anyhow::bail!(
                        "stream[{}] duplicate cable label '{}'",
                        stream_id,
                        cable.label
                    );
                }
                if cable.max_retransmits.is_some() && cable.max_packet_life_time.is_some() {
                    anyhow::bail!(
                        "stream[{}] cable '{}': max_retransmits and max_packet_life_time are mutually exclusive",
                        stream_id,
                        cable.label
                    );
                }
                if cable.capacity == 0 {
                    anyhow::bail!(
                        "stream[{}] cable '{}': capacity must be non-zero",
                        stream_id,
                        cable.label
                    );
                }
            }
            // DC endpoints must reference a declared cable: a misspelled or
            // missing label would otherwise only surface as a warn at attach
            // time. Reject it here so config errors fail loudly.
            #[cfg(feature = "source")]
            for source in &entry.sources {
                for ep in &source.cables {
                    if !seen_labels.contains(ep.label.as_str()) {
                        anyhow::bail!(
                            "stream[{}] source cable endpoint references undeclared cable '{}'",
                            stream_id,
                            ep.label
                        );
                    }
                }
            }
            #[cfg(feature = "target")]
            for target in &entry.targets {
                for ep in &target.cables {
                    if !seen_labels.contains(ep.label.as_str()) {
                        anyhow::bail!(
                            "stream[{}] target cable endpoint references undeclared cable '{}'",
                            stream_id,
                            ep.label
                        );
                    }
                }
            }
        }

        #[cfg(feature = "target")]
        for (stream_id, entry) in &self.stream.streams {
            let mut seen_urls = std::collections::HashSet::new();
            for target in &entry.targets {
                target.validate().map_err(|e| {
                    anyhow::anyhow!("stream[{}] target config error: {}", stream_id, e)
                })?;
                // Duplicate targets would keep displacing each other on
                // the downstream and flap forever; reject them at startup
                // instead.
                if !seen_urls.insert(target.url.trim().to_string()) {
                    anyhow::bail!("stream[{}] duplicate target url", stream_id);
                }
            }
        }
        Ok(())
    }
}

#[cfg(feature = "recorder")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecorderConfig {
    /// List of stream names to automatically record
    #[serde(default)]
    pub auto_streams: Vec<String>,

    /// Storage backend configuration
    #[serde(default)]
    pub storage: storage::StorageConfig,

    /// Node alias for identification (optional)
    #[serde(default)]
    pub node_alias: Option<String>,

    /// Optional path for recorder index file (index.json)
    #[serde(default)]
    pub index_path: Option<String>,

    /// Maximum duration in seconds for a single recording before rotation (0 disables auto-rotation)
    #[serde(default = "default_max_recording_seconds")]
    pub max_recording_seconds: u64,

    /// Async upload configuration
    #[serde(default)]
    pub upload: UploadConfig,
}

#[cfg(feature = "recorder")]
fn default_max_recording_seconds() -> u64 {
    86_400
}

#[cfg(feature = "recorder")]
impl Default for RecorderConfig {
    fn default() -> Self {
        Self {
            auto_streams: vec![],
            storage: Default::default(),
            node_alias: None,
            index_path: None,
            max_recording_seconds: default_max_recording_seconds(),
            upload: Default::default(),
        }
    }
}

#[cfg(feature = "recorder")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadConfig {
    /// Enable async uploads via Liveman presigned URLs
    #[serde(default)]
    pub enabled: bool,
    /// Liveman base URL, e.g. http://127.0.0.1:8888
    #[serde(default)]
    pub liveman_url: String,
    /// Liveman bearer token for presign API
    #[serde(default)]
    pub liveman_token: String,
    /// Queue file path for pending uploads
    #[serde(default = "default_upload_queue_path")]
    pub queue_path: String,
    /// Local spool directory for recordings before upload
    #[serde(default = "default_upload_local_dir")]
    pub local_dir: String,
    /// Presigned URL TTL seconds
    #[serde(default = "default_presign_ttl_seconds")]
    pub presign_ttl_seconds: u64,
    /// Upload loop interval in milliseconds
    #[serde(default = "default_upload_interval_ms")]
    pub interval_ms: u64,
    /// Maximum concurrent uploads
    #[serde(default = "default_upload_concurrency")]
    pub concurrency: usize,
}

#[cfg(feature = "recorder")]
impl Default for UploadConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            liveman_url: String::new(),
            liveman_token: String::new(),
            queue_path: default_upload_queue_path(),
            local_dir: default_upload_local_dir(),
            presign_ttl_seconds: default_presign_ttl_seconds(),
            interval_ms: default_upload_interval_ms(),
            concurrency: default_upload_concurrency(),
        }
    }
}

#[cfg(feature = "recorder")]
fn default_upload_queue_path() -> String {
    "./recordings/upload_queue.jsonl".to_string()
}

#[cfg(feature = "recorder")]
fn default_upload_local_dir() -> String {
    "./recordings".to_string()
}

#[cfg(feature = "recorder")]
fn default_presign_ttl_seconds() -> u64 {
    300
}

#[cfg(feature = "recorder")]
fn default_upload_interval_ms() -> u64 {
    2_000
}

#[cfg(feature = "recorder")]
fn default_upload_concurrency() -> usize {
    2
}
/// What to do when a hook script fails (non-zero exit, spawn error, or
/// timeout kill).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OnError {
    /// Skip the remaining hooks of the same event.
    #[default]
    Stop,
    /// Run every hook of the event even if an earlier one failed.
    Continue,
}

/// Hook scripts for stream-lifecycle events. Used both globally (`[hooks]`)
/// and per stream (`[stream.<name>.hooks]`); per-stream scripts run after
/// the global ones.
///
/// Scripts are executed directly (no shell). Each receives the event
/// metadata as argv (`<event> <stream> [reason]`) and as the environment
/// variables `LIVE777_EVENT` / `LIVE777_STREAM` / `LIVE777_REASON`;
/// publish events additionally export `LIVE777_SESSION`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HookConfig {
    /// Scripts run, in order, when a stream is created.
    #[serde(default)]
    pub on_stream_created: Vec<String>,
    /// Scripts run, in order, when a stream is deleted.
    #[serde(default)]
    pub on_stream_deleted: Vec<String>,
    /// Scripts run, in order, when a publisher attaches to a stream — a
    /// WHIP/cascade publisher, or a configured source starting (session id
    /// `virtual-source`). For on-demand streams this is the "someone is
    /// watching" signal that `on_stream_created` (fired at startup) cannot
    /// provide.
    #[serde(default)]
    pub on_publish_started: Vec<String>,
    /// Scripts run, in order, when a publisher detaches or a configured
    /// source stops. The stop reason (`peer-closed` / `api-deleted` /
    /// `idle-timeout`) is passed as argv[3] / `LIVE777_REASON`.
    #[serde(default)]
    pub on_publish_stopped: Vec<String>,
    /// Scripts run, in order, when a source's parameter set is changed
    /// through the admin tier API (`POST /api/sources/{stream}/tier`) — a
    /// tier is a named preset of source parameters, applying one
    /// re-provisions the source.  The scripts run **synchronously inside**
    /// the apply, before the tier's capture+encoder re-provisioning:
    /// hardware that must be reconfigured for the new parameter set
    /// (e.g. a camera sensor's mode gear on Rockchip-style V4L2 pipelines,
    /// where framerate is a sensor-mode property the capture node cannot
    /// change) is switched here so the subsequent pipeline rebuild starts
    /// on the right hardware state.  A failing script aborts the apply
    /// when `on_error = "stop"`, before the pipeline is touched.  When
    /// the apply does not reach the target state — aborted, or the
    /// pipeline rebuild failed and rolled back — the scripts run again
    /// with the source's *current* state, so hardware they switched is
    /// switched back (best effort; scripts must be idempotent).
    ///
    /// Unlike the lifecycle hooks these do not go through the queued hook
    /// executor.  argv is `<stream> <tier>`; the tier name is also
    /// exported as `LIVE777_SOURCE_TIER` (empty when the source runs its
    /// configured base profile), and the tier parameters as
    /// `LIVE777_SOURCE_WIDTH` / `LIVE777_SOURCE_HEIGHT` /
    /// `LIVE777_SOURCE_FPS` / `LIVE777_SOURCE_BITRATE` — the *declared*
    /// tier values on the pre-apply run (empty for unset fields), the
    /// pipeline's *actual* current values on the compensation run.
    #[serde(default)]
    pub on_source_changed: Vec<String>,
}

/// Global `[hooks]` section: hook scripts plus execution policy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HooksConfig {
    #[serde(flatten)]
    pub hooks: HookConfig,
    /// Per-script timeout in milliseconds; 0 disables the timeout.
    #[serde(default = "default_hook_timeout_ms")]
    pub timeout_ms: u64,
    /// Whether a failed script skips the remaining hooks of the same event.
    #[serde(default)]
    pub on_error: OnError,
}

impl Default for HooksConfig {
    fn default() -> Self {
        Self {
            hooks: HookConfig::default(),
            timeout_ms: default_hook_timeout_ms(),
            on_error: OnError::default(),
        }
    }
}

fn default_hook_timeout_ms() -> u64 {
    5_000
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StreamConfig {
    /// Per-stream configuration, keyed by stream name.
    ///
    /// Example:
    ///   [stream.dc-udp]
    ///   [[stream.dc-udp.cables]]
    ///   label = "control"
    ///   [[stream.dc-udp.cables.udp]]
    ///   listen = "0.0.0.0:8891"
    ///   target = "127.0.0.1:8890"
    ///
    ///   [stream.rtsp-cam]
    ///   [[stream.rtsp-cam.sources]]
    ///   url = "rtsp://..."
    #[serde(flatten)]
    pub streams: HashMap<String, StreamEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamEntry {
    /// Media input sources for this stream.
    #[serde(default)]
    pub sources: Vec<SourceConfig>,
    /// Declared datachannel cables of this stream: named, per-label message
    /// pipes with optional channel parameters and cable <-> UDP bridges.
    /// Channels whose label matches no declared cable mix onto the anonymous
    /// default bus pair.
    #[serde(default)]
    pub cables: Vec<CableConfig>,
    /// Optional per-stream strategy override.
    #[serde(default)]
    pub strategy: Option<api::strategy::Strategy>,
    /// Optional per-stream hooks, run after the global `[hooks]`.
    #[serde(default)]
    pub hooks: HookConfig,
    /// Start this stream's sources only while it has subscribers instead of at
    /// server startup. The last subscriber leaving stops the sources again
    /// after `on_demand_close_after_ms`.
    #[serde(default)]
    pub on_demand: bool,
    /// Grace period in milliseconds after the last subscriber leaves before
    /// on-demand sources are stopped.
    #[serde(default = "default_on_demand_close_after_ms")]
    pub on_demand_close_after_ms: u64,
    /// How long a subscriber waits for an on-demand source to become ready
    /// (codec known) before the subscribe fails.
    #[serde(default = "default_on_demand_start_timeout_ms")]
    pub on_demand_start_timeout_ms: u64,
    /// Static output targets: push this stream to downstream WHIP endpoints
    /// (declarative cascade-push), send it out as plain RTP/UDP to a
    /// multicast group or unicast address, and/or push it to an RTSP server
    /// as a client (ANNOUNCE/RECORD).
    #[cfg(feature = "target")]
    #[serde(default)]
    pub targets: Vec<TargetConfig>,
}

impl Default for StreamEntry {
    fn default() -> Self {
        Self {
            sources: Vec::new(),
            cables: Vec::new(),
            strategy: None,
            hooks: HookConfig::default(),
            on_demand: false,
            on_demand_close_after_ms: default_on_demand_close_after_ms(),
            on_demand_start_timeout_ms: default_on_demand_start_timeout_ms(),
            #[cfg(feature = "target")]
            targets: Vec::new(),
        }
    }
}

fn default_on_demand_close_after_ms() -> u64 {
    10_000
}

fn default_on_demand_start_timeout_ms() -> u64 {
    10_000
}

/// A static output target of a stream. Three flavors:
///
/// - `whip://`/`whips://`: media is pushed to a downstream WHIP endpoint
///   (declarative cascade-push), on par with how a WHEP source pulls media
///   in.
/// - `rtp://`: media is sent out as plain RTP over UDP to a multicast group
///   (e.g. a Unitree video receiver) or a unicast address.
/// - `rtsp://`: media is pushed to an RTSP server as a client
///   (ANNOUNCE/SETUP/RECORD), mirroring how an RTSP source pulls media in.
///
/// All are media-driven: sending starts when the stream gains a publisher
/// and stops when the publisher goes away; failures are retried with
/// backoff. A target on an `on_demand` stream acts as standing demand: its
/// sources are (re)started whenever the stream has neither a publisher nor
/// an active target session.
///
/// Multicast senders keep the kernel's default `IP_MULTICAST_LOOP`, so a
/// same-host SDP file source joined to the same group:port ingests the
/// target's own output — a feedback loop. Sending and ingesting the same
/// group:port on one host is a misconfiguration (use distinct groups or
/// ports for same-host demos).
#[cfg(feature = "target")]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TargetConfig {
    /// Downstream WHIP endpoint: `whip://[token@]host:port/whip/<stream>`
    /// (or `whips://`), or an RTP destination: `rtp://host:port`. A Bearer
    /// token can be carried as userinfo (WHIP only). The RTP host must be
    /// an IP literal (v6 in brackets); a multicast address sends to the
    /// group, anything else is unicast.
    pub url: String,
    /// Datachannel endpoints this target consumes, at the subscriber seat —
    /// the publisher's messages are sent to each endpoint's target, and its
    /// inbound packets are delivered to the publisher. Empty for media
    /// (WHIP/RTP/RTSP) targets.
    #[serde(default)]
    pub cables: Vec<CableEndpoint>,
    /// Outbound multicast interface for `rtp://` targets: an IPv4 address
    /// for IPv4 groups; an interface index or name for IPv6 groups. Unset
    /// lets the kernel choose. Only valid with a multicast `rtp://` url.
    #[serde(default)]
    pub multicast_interface: Option<String>,
    /// IPv4 multicast TTL / IPv6 multicast hops for `rtp://` targets
    /// (default 1). Only valid with a multicast `rtp://` url.
    #[serde(default)]
    pub ttl: Option<u32>,
    /// Payload type stamped on the video track's outgoing packets and
    /// advertised in the generated SDP (96-127, dynamic range). Unset keeps
    /// the automatic choice: the publisher's negotiated PT, or 96 for
    /// dynamic codecs. Only valid with an `rtp://` url.
    #[serde(default)]
    pub payload_type: Option<u32>,
    /// Write a receiver-side SDP file describing this target's output when
    /// sending starts (like ffmpeg's rtp output writing test.sdp). The
    /// file is directly consumable by live777's SDP file source
    /// (`source-sdp`), ffmpeg, and gstreamer. Unset disables. Only valid
    /// with an `rtp://` url.
    #[serde(default)]
    pub sdp_file: Option<String>,
}

#[cfg(feature = "target")]
impl TargetConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        let url = self.url.trim();
        if !self.cables.is_empty() {
            // DC target: consumes cables, not the media plane.
            if !url.is_empty() {
                anyhow::bail!("a target cannot mix url and cables; use separate entries");
            }
            if self.multicast_interface.is_some()
                || self.ttl.is_some()
                || self.payload_type.is_some()
                || self.sdp_file.is_some()
            {
                anyhow::bail!(
                    "multicast_interface, ttl, payload_type and sdp_file \
                     are only valid with an rtp:// target"
                );
            }
            for ep in &self.cables {
                validate_cable_endpoint(ep)?;
            }
            return Ok(());
        }
        if url.is_empty() {
            anyhow::bail!("a target needs either url or cables");
        }
        let scheme = url.split(':').next().unwrap_or("").to_ascii_lowercase();
        match scheme.as_str() {
            #[cfg(feature = "target-whip")]
            "whip" | "whips" => {
                if self.multicast_interface.is_some()
                    || self.ttl.is_some()
                    || self.payload_type.is_some()
                    || self.sdp_file.is_some()
                {
                    anyhow::bail!(
                        "multicast_interface, ttl, payload_type and sdp_file \
                         are only valid with an rtp:// target"
                    );
                }
                crate::stream::target::whip::validate_whip_target_url(url)
            }
            #[cfg(feature = "target-rtp")]
            "rtp" => crate::stream::target::rtp::validate_rtp_target(self),
            #[cfg(feature = "target-rtsp")]
            "rtsp" => crate::stream::target::rtsp::validate_rtsp_target(self),
            _ => anyhow::bail!("unsupported target url scheme: {url}"),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourceConfig {
    /// URL source for RTSP / WHEP / SDP inputs. Mutually exclusive with structured native fields.
    /// Supported: rtsp://, rtsps://, whep://, wheps://, wayland://, file://, .sdp
    #[serde(default)]
    pub url: Option<String>,

    /// Datachannel endpoints this source feeds, at the broadcast (publisher)
    /// seat — inbound packets are broadcast to every subscriber, and
    /// subscribers' replies are sent to each endpoint's target. Empty for
    /// media (RTSP/WHEP/SDP/native) sources.
    #[serde(default)]
    pub cables: Vec<CableEndpoint>,

    /// Interface for joining multicast groups (SDP file sources whose SDP
    /// connection address is a multicast group, e.g. `c=IN IP4 230.1.1.1`).
    /// An IPv4 address selects the interface for IPv4 groups; IPv6 groups
    /// take an interface index or name (a `%zone` on the SDP address, e.g.
    /// `c=IN IP6 ff12::1%eth0`, is the fallback). Unset lets the kernel
    /// choose, which only receives traffic arriving on the default-route
    /// interface and cannot pick link-local IPv6 groups (ff02::/16,
    /// ff12::/16) — those always need an explicit interface.
    /// Ignored by non-SDP sources.
    #[serde(default)]
    pub multicast_interface: Option<String>,

    /// Capture config (required for the video leg of structured native
    /// sources).
    #[cfg(feature = "native-source")]
    #[serde(default)]
    pub capture: Option<crate::stream::source::source_config::CaptureSpec>,

    /// Encoder config (required for the video leg of structured native
    /// sources).
    #[cfg(feature = "native-source")]
    #[serde(default)]
    pub encoder: Option<crate::stream::source::source_config::EncoderSpec>,

    /// Audio capture config (required for the audio leg of structured
    /// native sources; needs the `encoder-opus` feature).
    #[cfg(feature = "native-source")]
    #[serde(default)]
    pub audio_capture: Option<crate::stream::source::source_config::AudioCaptureSpec>,

    /// Audio encoder config (required for the audio leg of structured
    /// native sources; needs the `encoder-opus` feature).
    #[cfg(feature = "native-source")]
    #[serde(default)]
    pub audio_encoder: Option<crate::stream::source::source_config::AudioEncoderSpec>,

    /// RTP output params (optional, defaults apply).
    #[cfg(feature = "native-source")]
    #[serde(default)]
    pub output: crate::stream::source::source_config::OutputSpec,

    /// Named quality tiers (bitrate presets) for this source.
    #[cfg(feature = "native-source")]
    #[serde(default)]
    pub tiers: Vec<crate::stream::source::source_config::TierSpec>,
}

/// Whether `s` can be a network interface name: kernel names are at most
/// 15 bytes (IFNAMSIZ-1) and conventionally use this charset (`eth0`,
/// `vlan.100`, `br-lan`).  Looser than the kernel on purpose — validation
/// only needs to catch mistyped IPs/indexes; a bogus name fails with a
/// clear error when the source resolves it at start.
fn is_plausible_interface_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 15
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

impl SourceConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        #[cfg(feature = "native-source")]
        {
            // A structured native source is video-only (capture + encoder),
            // audio-only (audio_capture + audio_encoder), or video+audio.
            // Each leg must be complete or absent entirely.
            let video_present = self.capture.is_some() || self.encoder.is_some();
            let audio_present = self.audio_capture.is_some() || self.audio_encoder.is_some();
            if video_present || audio_present {
                if video_present {
                    if self.capture.is_none() {
                        anyhow::bail!("capture is required for native sources");
                    }
                    if self.encoder.is_none() {
                        anyhow::bail!("encoder is required for native sources");
                    }
                }
                if audio_present {
                    if self.audio_capture.is_none() {
                        anyhow::bail!("audio_capture is required for native audio sources");
                    }
                    if self.audio_encoder.is_none() {
                        anyhow::bail!("audio_encoder is required for native audio sources");
                    }
                }
                self.to_spec("config")
                    .expect("complete leg checked above")
                    .validate()?;
                if self.multicast_interface.is_some() {
                    tracing::warn!(
                        "multicast_interface is only used by SDP file sources; it is ignored for this source"
                    );
                }
                return Ok(());
            }
        }

        let url = self.url.as_deref().unwrap_or("");

        // DC sources feed cables, not the media plane.
        if !self.cables.is_empty() {
            if !url.is_empty() {
                anyhow::bail!("a source cannot mix url and cables; use separate entries");
            }
            if self.multicast_interface.is_some() {
                anyhow::bail!("multicast_interface is only valid with SDP file sources");
            }
            for ep in &self.cables {
                validate_cable_endpoint(ep)?;
            }
            return Ok(());
        }

        if url.is_empty() {
            anyhow::bail!("either url, capture, or audio_capture must be set");
        }

        let url_lower = url.to_lowercase();

        if let Some(iface) = self.multicast_interface.as_deref() {
            let iface = iface.trim();
            if iface.parse::<std::net::IpAddr>().is_err()
                && iface.parse::<u32>().is_err()
                && !is_plausible_interface_name(iface)
            {
                anyhow::bail!(
                    "multicast_interface must be an IP address, an interface index, or an interface name, got '{iface}'"
                );
            }
            let is_sdp_source = url_lower.starts_with("file://") || url_lower.ends_with(".sdp");
            if !is_sdp_source {
                tracing::warn!(
                    "multicast_interface is only used by SDP file sources; it is ignored for this source"
                );
            }
        }

        if !url_lower.starts_with("rtsp://")
            && !url_lower.starts_with("rtsps://")
            && !url_lower.starts_with("whep://")
            && !url_lower.starts_with("wheps://")
            && !url_lower.starts_with("wayland://")
            && !url_lower.starts_with("file://")
            && !url_lower.ends_with(".sdp")
        {
            // Scheme-only message: echoing the full URL could leak embedded
            // credentials (e.g. whep://token@…) into startup error logs.
            let scheme = url.split_once("://").map(|(s, _)| s).unwrap_or("<none>");
            anyhow::bail!(
                "Unsupported source URL scheme '{scheme}'. Valid: rtsp://, rtsps://, whep://, wheps://, wayland://, file://, .sdp"
            );
        }
        Ok(())
    }

    /// Build a `SourceSpec` from structured fields (for native sources).
    ///
    /// Returns `Some` when at least one complete media leg exists (video:
    /// capture + encoder; audio: audio_capture + audio_encoder); `None`
    /// when no structured fields are set at all (a URL source).  Half-legs
    /// are rejected by [`SourceConfig::validate`], so they never reach the
    /// `Some` branch.
    #[cfg(feature = "native-source")]
    pub fn to_spec(
        &self,
        stream_id: &str,
    ) -> Option<crate::stream::source::source_config::SourceSpec> {
        let video_complete = self.capture.is_some() && self.encoder.is_some();
        let audio_complete = self.audio_capture.is_some() && self.audio_encoder.is_some();
        if !video_complete && !audio_complete {
            return None;
        }
        Some(crate::stream::source::source_config::SourceSpec {
            stream_id: stream_id.to_string(),
            capture: self.capture.clone(),
            encoder: self.encoder.clone(),
            audio_capture: self.audio_capture.clone(),
            audio_encoder: self.audio_encoder.clone(),
            output: self.output.clone(),
            tiers: self.tiers.clone(),
        })
    }
}

#[cfg(feature = "rtsp")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RtspConfig {
    /// RTSP server listen URL.  Accepts two forms:
    ///
    /// - `rtsp://[user:pass@]host:port` — full URL; when credentials are
    ///   present Digest authentication is enabled automatically.
    /// - `host:port` — bare socket address (no auth).
    ///
    /// Examples: `rtsp://admin:secret@0.0.0.0:8554`, `0.0.0.0:8554`
    #[serde(default = "default_rtsp_listen")]
    pub listen: String,
    /// Maximum number of concurrent RTSP sessions.  New connections are
    /// refused when this limit is reached.
    #[serde(default = "default_rtsp_max_connections")]
    pub max_connections: usize,
    /// RTSP session timeout in seconds.  Sessions without activity are
    /// cleaned up after this duration.
    #[serde(default = "default_rtsp_session_timeout")]
    pub session_timeout: u64,
    /// Realm advertised in the `WWW-Authenticate` challenge.  Only used
    /// when credentials are present in the listen URL.
    #[serde(default = "default_rtsp_realm")]
    pub realm: String,
}

/// Parsed form of [`RtspConfig::listen`].
#[derive(Debug, Clone)]
pub struct RtspListen {
    pub addr: std::net::SocketAddr,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl RtspListen {
    pub fn parse(listen: &str) -> Result<Self, String> {
        if listen.starts_with("rtsp://") {
            #[cfg(feature = "rtsp")]
            {
                Self::parse_url(listen)
            }
            #[cfg(not(feature = "rtsp"))]
            {
                Err("RTSP URL syntax is not supported without the 'rtsp' feature".into())
            }
        } else {
            let addr: std::net::SocketAddr = listen
                .parse()
                .map_err(|e| format!("invalid RTSP listen address '{listen}': {e}"))?;
            Ok(Self {
                addr,
                username: None,
                password: None,
            })
        }
    }

    #[cfg(feature = "rtsp")]
    fn parse_url(listen: &str) -> Result<Self, String> {
        let url = url::Url::parse(listen)
            .map_err(|e| format!("invalid RTSP listen URL '{listen}': {e}"))?;
        if url.scheme() != "rtsp" {
            return Err(format!("RTSP listen URL must use rtsp scheme: '{listen}'"));
        }

        let port = url
            .port()
            .ok_or_else(|| format!("RTSP listen URL must include a port: '{listen}'"))?;
        let host = url
            .host()
            .ok_or_else(|| format!("RTSP listen URL must include a host: '{listen}'"))?;
        let addr = match host {
            url::Host::Ipv4(ip) => std::net::SocketAddr::new(std::net::IpAddr::V4(ip), port),
            url::Host::Ipv6(ip) => std::net::SocketAddr::new(std::net::IpAddr::V6(ip), port),
            url::Host::Domain(domain) => {
                use std::net::ToSocketAddrs;

                (domain, port)
                    .to_socket_addrs()
                    .map_err(|e| format!("failed to resolve RTSP listen host '{domain}': {e}"))?
                    .next()
                    .ok_or_else(|| format!("RTSP listen host '{domain}' resolved no addresses"))?
            }
        };

        let raw_username = url.username();
        let raw_password = url.password();

        if raw_username.is_empty() && raw_password.is_some() {
            return Err(format!(
                "RTSP listen URL password requires a username: '{listen}'"
            ));
        }
        if !raw_username.is_empty() && raw_password.is_none() {
            return Err(format!(
                "RTSP listen URL username requires a password: '{listen}'"
            ));
        }

        let username = (!raw_username.is_empty())
            .then(|| percent_decode_url_component(raw_username))
            .transpose()?;
        let password = raw_password.map(percent_decode_url_component).transpose()?;

        Ok(Self {
            addr,
            username,
            password,
        })
    }

    pub fn enable_auth(&self) -> bool {
        self.username.is_some() && self.password.is_some()
    }
}

#[cfg(feature = "rtsp")]
fn percent_decode_url_component(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(format!(
                    "invalid percent escape in RTSP listen URL: '{input}'"
                ));
            }
            let high = hex_value(bytes[i + 1])
                .ok_or_else(|| format!("invalid percent escape in RTSP listen URL: '{input}'"))?;
            let low = hex_value(bytes[i + 2])
                .ok_or_else(|| format!("invalid percent escape in RTSP listen URL: '{input}'"))?;
            decoded.push((high << 4) | low);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }

    String::from_utf8(decoded)
        .map_err(|e| format!("RTSP listen URL credentials are not valid UTF-8: {e}"))
}

#[cfg(feature = "rtsp")]
fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(all(test, feature = "rtsp"))]
mod rtsp_listen_tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    #[test]
    fn parses_bare_socket_address_without_auth() {
        let listen = RtspListen::parse("0.0.0.0:8554").unwrap();

        assert_eq!(
            listen.addr,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8554)
        );
        assert_eq!(listen.username, None);
        assert_eq!(listen.password, None);
        assert!(!listen.enable_auth());
    }

    #[test]
    fn parses_rtsp_url_with_ipv4_and_credentials() {
        let listen = RtspListen::parse("rtsp://admin:secret@0.0.0.0:8554").unwrap();

        assert_eq!(
            listen.addr,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8554)
        );
        assert_eq!(listen.username.as_deref(), Some("admin"));
        assert_eq!(listen.password.as_deref(), Some("secret"));
        assert!(listen.enable_auth());
    }

    #[test]
    fn parses_rtsp_url_with_ipv6_and_path() {
        let listen = RtspListen::parse("rtsp://user:pass@[::]:8554/live?ignored=1").unwrap();

        assert_eq!(
            listen.addr,
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 8554)
        );
        assert_eq!(listen.username.as_deref(), Some("user"));
        assert_eq!(listen.password.as_deref(), Some("pass"));
    }

    #[test]
    fn decodes_percent_encoded_credentials() {
        let listen = RtspListen::parse("rtsp://user%40mail:p%3A%2Fss@127.0.0.1:8554").unwrap();

        assert_eq!(listen.username.as_deref(), Some("user@mail"));
        assert_eq!(listen.password.as_deref(), Some("p:/ss"));
    }

    #[test]
    fn rejects_rtsp_url_without_port() {
        let err = RtspListen::parse("rtsp://127.0.0.1").unwrap_err();

        assert!(err.contains("must include a port"));
    }

    #[test]
    fn rejects_rtsp_url_with_password_but_no_username() {
        let err = RtspListen::parse("rtsp://:secret@127.0.0.1:8554").unwrap_err();

        assert!(err.contains("password requires a username"));
    }

    #[test]
    fn rejects_rtsp_url_with_username_but_no_password() {
        let err = RtspListen::parse("rtsp://admin@127.0.0.1:8554").unwrap_err();

        assert!(err.contains("username requires a password"));
    }
}

#[cfg(feature = "rtsp")]
impl Default for RtspConfig {
    fn default() -> Self {
        Self {
            listen: default_rtsp_listen(),
            max_connections: default_rtsp_max_connections(),
            session_timeout: default_rtsp_session_timeout(),
            realm: default_rtsp_realm(),
        }
    }
}

#[cfg(feature = "rtsp")]
fn default_rtsp_listen() -> String {
    "0.0.0.0:8554".to_string()
}

#[cfg(feature = "rtsp")]
fn default_rtsp_max_connections() -> usize {
    rtsp::server_constants::DEFAULT_MAX_CONNECTIONS
}

#[cfg(feature = "rtsp")]
fn default_rtsp_session_timeout() -> u64 {
    rtsp::server_constants::DEFAULT_SESSION_TIMEOUT
}

#[cfg(feature = "rtsp")]
fn default_rtsp_realm() -> String {
    "live777".to_string()
}

#[cfg(feature = "target")]
#[cfg(test)]
mod target_tests {
    use super::*;

    #[cfg(feature = "target-rtp")]
    fn rtp_target(url: &str) -> TargetConfig {
        TargetConfig {
            url: url.to_string(),
            cables: vec![],
            multicast_interface: None,
            ttl: None,
            payload_type: None,
            sdp_file: None,
        }
    }

    #[cfg(feature = "target-whip")]
    #[test]
    fn target_config_validate_accepts_whip_schemes() {
        for url in [
            "whip://edge-1:7777/whip/cam1",
            "whips://edge-1/whip/cam1",
            "whip://token@edge-1:7777/whip/cam1",
            "WHIP://edge-1/whip/cam1",
        ] {
            let target = TargetConfig {
                url: url.into(),
                cables: vec![],
                multicast_interface: None,
                ttl: None,
                payload_type: None,
                sdp_file: None,
            };
            target.validate().unwrap_or_else(|e| panic!("{url}: {e}"));
        }
    }

    #[cfg(feature = "target-whip")]
    #[test]
    fn target_config_validate_rejects_bad_input() {
        for url in [
            "",
            "whep://edge-1/whep/cam1",
            "rtmp://edge-1/cam1",
            "whip://user:pass@edge-1/whip/cam1",
        ] {
            let target = TargetConfig {
                url: url.into(),
                cables: vec![],
                multicast_interface: None,
                ttl: None,
                payload_type: None,
                sdp_file: None,
            };
            assert!(target.validate().is_err(), "{url} must be rejected");
        }
        // A scheme whose feature is disabled falls through to the same
        // unsupported-scheme rejection.
        #[cfg(not(feature = "target-rtsp"))]
        {
            let target = TargetConfig {
                url: "rtsp://edge-1/cam1".into(),
                cables: vec![],
                multicast_interface: None,
                ttl: None,
                payload_type: None,
                sdp_file: None,
            };
            assert!(
                target.validate().is_err(),
                "rtsp:// must be rejected without the target-rtsp feature"
            );
        }
    }

    #[cfg(feature = "target-rtsp")]
    #[test]
    fn target_config_validate_accepts_rtsp_schemes() {
        for url in [
            "rtsp://mediamtx:8554/cam1",
            "rtsp://user:pass@edge-1/cam1",
            "rtsp://edge-1/cam1?transport=tcp",
            "RTSP://edge-1/cam1",
        ] {
            let target = TargetConfig {
                url: url.into(),
                cables: vec![],
                multicast_interface: None,
                ttl: None,
                payload_type: None,
                sdp_file: None,
            };
            target.validate().unwrap_or_else(|e| panic!("{url}: {e}"));
        }
    }

    #[cfg(feature = "target-whip")]
    #[test]
    fn target_config_validate_rejects_whip_url_with_multicast_options() {
        let target = TargetConfig {
            url: "whip://edge-1:7777/whip/cam1".into(),
            cables: vec![],
            multicast_interface: Some("192.168.1.10".into()),
            ttl: None,
            payload_type: None,
            sdp_file: None,
        };
        let err = target.validate().unwrap_err().to_string();
        assert!(
            err.contains("rtp://"),
            "error must point at rtp:// targets: {err}"
        );

        let target = TargetConfig {
            url: "whip://edge-1:7777/whip/cam1".into(),
            cables: vec![],
            multicast_interface: None,
            ttl: Some(16),
            payload_type: None,
            sdp_file: None,
        };
        assert!(target.validate().is_err());
    }

    #[cfg(feature = "target-rtp")]
    #[test]
    fn target_config_validate_accepts_rtp_urls() {
        for url in [
            "rtp://230.1.1.1:1720",
            "rtp://192.168.1.10:5004",
            "rtp://[ff12::1]:1720",
            "RTP://230.1.1.1:1720",
        ] {
            let target = TargetConfig {
                url: url.into(),
                cables: vec![],
                multicast_interface: None,
                ttl: None,
                payload_type: None,
                sdp_file: None,
            };
            target.validate().unwrap_or_else(|e| panic!("{url}: {e}"));
        }
    }

    #[cfg(feature = "target-rtp")]
    #[test]
    fn target_config_validate_accepts_multicast_rtp_options() {
        let target = TargetConfig {
            url: "rtp://230.1.1.1:1720".into(),
            cables: vec![],
            multicast_interface: Some("192.168.1.10".into()),
            ttl: Some(16),
            payload_type: None,
            sdp_file: None,
        };
        target.validate().unwrap();

        let target = TargetConfig {
            url: "rtp://[ff12::1]:1720".into(),
            cables: vec![],
            multicast_interface: Some("2".into()),
            ttl: Some(255),
            payload_type: None,
            sdp_file: None,
        };
        target.validate().unwrap();
    }

    #[cfg(feature = "target-rtp")]
    #[test]
    fn target_config_validate_rejects_bad_rtp_urls() {
        for url in [
            "rtp://",
            "rtp://230.1.1.1",
            "rtp://camera.local:1720",
            "rtp://user@230.1.1.1:1720",
            "rtp://230.1.1.1:1720/x",
            "rtp://230.1.1.1:0",
        ] {
            let target = TargetConfig {
                url: url.into(),
                cables: vec![],
                multicast_interface: None,
                ttl: None,
                payload_type: None,
                sdp_file: None,
            };
            assert!(target.validate().is_err(), "{url} must be rejected");
        }
    }

    #[cfg(feature = "target-rtp")]
    #[test]
    fn target_config_validate_rejects_bad_rtp_options() {
        // TTL out of range.
        let target = TargetConfig {
            url: "rtp://230.1.1.1:1720".into(),
            cables: vec![],
            multicast_interface: None,
            ttl: Some(256),
            payload_type: None,
            sdp_file: None,
        };
        assert!(target.validate().is_err());

        // IPv4 group: the interface must be an IPv4 address, not a name or
        // an interface index (those are the IPv6 form).
        for interface in ["eth0", "2"] {
            let target = TargetConfig {
                url: "rtp://230.1.1.1:1720".into(),
                cables: vec![],
                multicast_interface: Some(interface.into()),
                ttl: None,
                payload_type: None,
                sdp_file: None,
            };
            let err = target.validate().unwrap_err().to_string();
            assert!(
                err.contains("multicast_interface"),
                "error must name multicast_interface: {err}"
            );
        }

        // IPv6 group: an IPv4 interface address does not fit.
        let target = TargetConfig {
            url: "rtp://[ff12::1]:1720".into(),
            cables: vec![],
            multicast_interface: Some("192.168.1.10".into()),
            ttl: None,
            payload_type: None,
            sdp_file: None,
        };
        assert!(target.validate().is_err());

        // Unicast destination: multicast-only options are rejected.
        for (interface, ttl) in [(Some("192.168.1.10"), None), (None, Some(16))] {
            let target = TargetConfig {
                url: "rtp://192.168.1.10:5004".into(),
                cables: vec![],
                multicast_interface: interface.map(str::to_string),
                ttl,
                payload_type: None,
                sdp_file: None,
            };
            let err = target.validate().unwrap_err().to_string();
            assert!(
                err.contains("multicast"),
                "error must say multicast-only: {err}"
            );
        }
    }

    #[cfg(feature = "target-rtp")]
    #[test]
    fn target_config_validate_accepts_payload_type_and_sdp_file() {
        let target = TargetConfig {
            url: "rtp://230.1.1.1:1720".into(),
            cables: vec![],
            payload_type: Some(96),
            sdp_file: Some("/etc/live777/robot-cam.sdp".into()),
            multicast_interface: None,
            ttl: None,
        };
        target.validate().unwrap();

        // The whole dynamic range is usable.
        let target = TargetConfig {
            payload_type: Some(127),
            ..rtp_target("rtp://230.1.1.1:1720")
        };
        target.validate().unwrap();
    }

    #[cfg(feature = "target-rtp")]
    #[test]
    fn target_config_validate_rejects_payload_type_outside_dynamic_range() {
        for pt in [0, 95, 128, 200] {
            let target = TargetConfig {
                payload_type: Some(pt),
                ..rtp_target("rtp://230.1.1.1:1720")
            };
            let err = target.validate().unwrap_err().to_string();
            assert!(
                err.contains("payload_type") && err.contains("96"),
                "error must explain the dynamic range: {err}"
            );
        }
    }

    #[cfg(feature = "target-whip")]
    #[test]
    fn target_config_validate_rejects_whip_url_with_rtp_options() {
        // payload_type and sdp_file follow the same rule as the multicast
        // options: an rtp://-only knob on a WHIP target is rejected.
        let target = TargetConfig {
            url: "whip://edge-1:7777/whip/cam1".into(),
            cables: vec![],
            multicast_interface: None,
            ttl: None,
            payload_type: Some(96),
            sdp_file: None,
        };
        let err = target.validate().unwrap_err().to_string();
        assert!(
            err.contains("rtp://"),
            "error must point at rtp:// targets: {err}"
        );

        let target = TargetConfig {
            url: "whip://edge-1:7777/whip/cam1".into(),
            cables: vec![],
            multicast_interface: None,
            ttl: None,
            payload_type: None,
            sdp_file: Some("cam.sdp".into()),
        };
        assert!(target.validate().is_err());
    }

    #[test]
    fn stream_entry_targets_roundtrip_toml() {
        let entry: StreamEntry = toml::from_str(
            r#"
            [[targets]]
            url = "whip://token@edge-1:7777/whip/cam1"
            "#,
        )
        .unwrap();
        assert_eq!(entry.targets.len(), 1);
        assert_eq!(entry.targets[0].url, "whip://token@edge-1:7777/whip/cam1");
        assert_eq!(entry.targets[0].multicast_interface, None);
        assert_eq!(entry.targets[0].ttl, None);
        assert_eq!(entry.targets[0].payload_type, None);
        assert_eq!(entry.targets[0].sdp_file, None);
    }

    #[cfg(feature = "target-rtp")]
    #[test]
    fn stream_entry_rtp_target_roundtrip_toml() {
        let entry: StreamEntry = toml::from_str(
            r#"
            [[targets]]
            url = "rtp://230.1.1.1:1720"
            multicast_interface = "192.168.123.10"
            ttl = 16
            payload_type = 96
            sdp_file = "/etc/live777/robot-cam.sdp"
            "#,
        )
        .unwrap();
        assert_eq!(entry.targets.len(), 1);
        assert_eq!(entry.targets[0].url, "rtp://230.1.1.1:1720");
        assert_eq!(
            entry.targets[0].multicast_interface.as_deref(),
            Some("192.168.123.10")
        );
        assert_eq!(entry.targets[0].ttl, Some(16));
        assert_eq!(entry.targets[0].payload_type, Some(96));
        assert_eq!(
            entry.targets[0].sdp_file.as_deref(),
            Some("/etc/live777/robot-cam.sdp")
        );
    }

    #[test]
    fn config_validate_reports_stream_target_error() {
        let mut cfg = Config::default();
        cfg.stream.streams.insert(
            "cam1".to_string(),
            StreamEntry {
                targets: vec![TargetConfig {
                    url: "whep://edge-1/whep/cam1".into(),
                    cables: vec![],
                    multicast_interface: None,
                    ttl: None,
                    payload_type: None,
                    sdp_file: None,
                }],
                ..Default::default()
            },
        );
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("cam1"), "error must name the stream: {err}");
    }

    #[test]
    fn config_validate_rejects_duplicate_target_urls() {
        // Both schemes funnel through the same duplicate check; use whichever
        // this feature set validates.
        let url = if cfg!(feature = "target-whip") {
            "whip://edge-1:7777/whip/cam1"
        } else {
            "rtp://230.1.1.1:1720"
        };
        let mut cfg = Config::default();
        cfg.stream.streams.insert(
            "cam1".to_string(),
            StreamEntry {
                targets: vec![
                    TargetConfig {
                        url: url.into(),
                        cables: vec![],
                        multicast_interface: None,
                        ttl: None,
                        payload_type: None,
                        sdp_file: None,
                    },
                    TargetConfig {
                        url: url.into(),
                        cables: vec![],
                        multicast_interface: None,
                        ttl: None,
                        payload_type: None,
                        sdp_file: None,
                    },
                ],
                ..Default::default()
            },
        );
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("duplicate"), "error must say duplicate: {err}");
    }
}
