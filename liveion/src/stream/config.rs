use crate::config::Config;

use std::net::SocketAddr;
use webrtc::peer_connection::RTCIceServer;

#[derive(Clone)]
pub struct ManagerConfig {
    pub ice_servers: Vec<RTCIceServer>,
    /// Ephemeral per-connection UDP bind addresses for server-side sessions
    /// when `ice_udp_mux` is `None` (empty when UDP is disabled or muxed).
    pub ice_udp_addrs: Vec<SocketAddr>,
    /// Single shared WebRTC UDP listen address (single-port mux mode),
    /// auto-enabled when `[webrtc] ice_addrs` specifies a fixed `udp://` port.
    pub ice_udp_mux: Option<SocketAddr>,
    /// Per-connection ICE-TCP bind addresses (when `[webrtc] ice_addrs`
    /// specifies `"tcp://auto"` or `tcp://...:0`).
    pub ice_tcp_addrs: Vec<SocketAddr>,
    /// Single shared WebRTC ICE-TCP listen address (single-port mux mode),
    /// auto-enabled when `[webrtc] ice_addrs` specifies a fixed `tcp://` port.
    pub ice_tcp_mux: Option<SocketAddr>,
    /// Outgoing ICE bind addresses derived for WHEP pull sources (never pins
    /// a server mux port).
    #[cfg_attr(not(feature = "source"), allow(dead_code))]
    pub outgoing_ice_addrs: api::webrtc::IceClientAddrs,
    pub ice_lite: bool,
    pub ice_external_ips: Vec<String>,
    pub ice_external_ip_type: api::webrtc::IceExternalIpType,
    pub stream: crate::config::StreamConfig,
    /// Global strategy (used directly and merged with per-stream overrides).
    pub strategy: api::strategy::Strategy,
}

impl ManagerConfig {
    pub fn from_config(cfg: Config) -> Self {
        let ice_servers = iceserver::to_rtc_ice_servers(cfg.ice_servers);
        let transports = api::webrtc::resolve_webrtc_ice_transports(&cfg.webrtc.ice_addrs)
            .unwrap_or_else(|e| panic!("Invalid webrtc.ice_addrs configuration: {e}"));
        let outgoing_ice_addrs = api::webrtc::outgoing_ice_addrs(&transports);
        let ice_external_ips =
            api::webrtc::normalize_webrtc_ice_external_ips(&cfg.webrtc.ice_external_ips)
                .unwrap_or_else(|e| panic!("Invalid webrtc.ice_external_ips configuration: {e}"));
        let (ice_udp_addrs, ice_udp_mux) = match transports.udp {
            api::webrtc::IceTransportAddrs::Disabled => (Vec::new(), None),
            api::webrtc::IceTransportAddrs::PerConnection(addrs) => (addrs, None),
            api::webrtc::IceTransportAddrs::Mux(addr) => (Vec::new(), Some(addr)),
        };
        let (ice_tcp_addrs, ice_tcp_mux) = match transports.tcp {
            api::webrtc::IceTransportAddrs::Disabled => (Vec::new(), None),
            api::webrtc::IceTransportAddrs::PerConnection(addrs) => (addrs, None),
            api::webrtc::IceTransportAddrs::Mux(addr) => (Vec::new(), Some(addr)),
        };
        Self {
            ice_servers,
            ice_udp_addrs,
            ice_udp_mux,
            ice_tcp_addrs,
            ice_tcp_mux,
            outgoing_ice_addrs,
            ice_lite: cfg.webrtc.ice_lite,
            ice_external_ips,
            ice_external_ip_type: cfg.webrtc.ice_external_ip_type,
            stream: cfg.stream,
            strategy: cfg.strategy,
        }
    }

    /// Return the effective strategy for a stream, merging the global strategy
    /// with any per-stream override configured under `[stream.<name>.strategy]`.
    pub fn effective_strategy(&self, stream: &str) -> api::strategy::Strategy {
        let override_strategy = self
            .stream
            .streams
            .get(stream)
            .and_then(|e| e.strategy.as_ref());
        api::strategy::Strategy::effective(&self.strategy, override_strategy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn strategy(
        cascade_push_close_sub: bool,
        auto_create_whip: bool,
        auto_create_whep: bool,
        auto_delete_whip: i64,
        auto_delete_whep: i64,
    ) -> api::strategy::Strategy {
        api::strategy::Strategy {
            cascade_push_close_sub,
            auto_create_whip,
            auto_create_whep,
            override_publisher: true,
            auto_delete_whip: api::strategy::AutoDestrayTime(auto_delete_whip),
            auto_delete_whep: api::strategy::AutoDestrayTime(auto_delete_whep),
        }
    }

    fn config_with_strategy(
        global: api::strategy::Strategy,
        streams: HashMap<String, crate::config::StreamEntry>,
    ) -> Config {
        Config {
            strategy: global,
            stream: crate::config::StreamConfig { streams },
            ..Default::default()
        }
    }

    #[test]
    fn test_effective_strategy_no_override() {
        let global = strategy(false, true, true, -1, -1);
        let cfg = config_with_strategy(global.clone(), HashMap::new());
        let manager_cfg = ManagerConfig::from_config(cfg);
        let effective = manager_cfg.effective_strategy("unknown");
        assert_eq!(effective, global);
    }

    #[test]
    fn test_effective_strategy_with_override() {
        let global = strategy(false, true, true, -1, -1);
        let mut streams = HashMap::new();
        streams.insert(
            "cam1".to_string(),
            crate::config::StreamEntry {
                strategy: Some(strategy(true, false, false, 0, 1000)),
                ..Default::default()
            },
        );
        let cfg = config_with_strategy(global, streams);
        let manager_cfg = ManagerConfig::from_config(cfg);
        let effective = manager_cfg.effective_strategy("cam1");
        assert!(effective.cascade_push_close_sub);
        assert!(!effective.auto_create_whip);
        assert!(!effective.auto_create_whep);
        assert_eq!(
            effective.auto_delete_whip,
            api::strategy::AutoDestrayTime(0)
        );
        assert_eq!(
            effective.auto_delete_whep,
            api::strategy::AutoDestrayTime(1000)
        );
    }

    #[test]
    fn test_effective_strategy_unknown_stream_uses_global() {
        let global = strategy(true, false, false, 500, 1500);
        let mut streams = HashMap::new();
        streams.insert(
            "cam1".to_string(),
            crate::config::StreamEntry {
                strategy: Some(strategy(false, true, true, 0, 1000)),
                ..Default::default()
            },
        );
        let cfg = config_with_strategy(global.clone(), streams);
        let manager_cfg = ManagerConfig::from_config(cfg);
        let effective = manager_cfg.effective_strategy("unknown");
        assert_eq!(effective, global);
    }
}
