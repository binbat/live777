use anyhow::{Result, anyhow};
use libwish::Client;
use rtc::ice::mdns::MulticastDnsMode;
use rtc::ice::network_type::NetworkType;
use std::sync::Arc;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceGatheringState, RTCPeerConnectionState, RTCSessionDescription, SettingEngine,
    SettingEngineBuilder,
};

const OFFER_ICE_CANDIDATE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
const DISABLE_MDNS_ENV: &str = "LIVE777_WEBRTC_DISABLE_MDNS";

pub fn default_ice_addrs() -> api::webrtc::IceClientAddrs {
    api::webrtc::resolve_webrtc_ice_client_addrs(&[]).expect("default ICE addrs are valid")
}

pub fn setting_engine() -> SettingEngine {
    setting_engine_for_ice(&default_ice_addrs())
}

pub fn setting_engine_for_ice(addrs: &api::webrtc::IceClientAddrs) -> SettingEngine {
    setting_engine_with_options(
        std::env::var(DISABLE_MDNS_ENV).is_ok_and(|value| value == "1"),
        addrs,
    )
}

pub(crate) fn setting_engine_for_ice_with_nat(
    addrs: &api::webrtc::IceClientAddrs,
    external_ips: &[String],
    external_ip_type: api::webrtc::IceExternalIpType,
) -> SettingEngine {
    setting_engine_with_nat_options(
        std::env::var(DISABLE_MDNS_ENV).is_ok_and(|value| value == "1"),
        addrs,
        external_ips,
        external_ip_type,
    )
}

fn network_types_for_ice(addrs: &api::webrtc::IceClientAddrs) -> Vec<NetworkType> {
    let mut network_types = Vec::new();
    if !addrs.udp.is_empty() {
        network_types.push(NetworkType::Udp4);
        network_types.push(NetworkType::Udp6);
    }
    if !addrs.tcp.is_empty() {
        network_types.push(NetworkType::Tcp4);
        network_types.push(NetworkType::Tcp6);
    }
    network_types
}

fn setting_engine_with_options(
    disable_mdns: bool,
    addrs: &api::webrtc::IceClientAddrs,
) -> SettingEngine {
    setting_engine_with_nat_options(
        disable_mdns,
        addrs,
        &[],
        api::webrtc::IceExternalIpType::default(),
    )
}

fn setting_engine_with_nat_options(
    disable_mdns: bool,
    addrs: &api::webrtc::IceClientAddrs,
    external_ips: &[String],
    external_ip_type: api::webrtc::IceExternalIpType,
) -> SettingEngine {
    let builder = SettingEngineBuilder::new();
    let builder = if disable_mdns {
        builder.with_multicast_dns_mode(MulticastDnsMode::Disabled)
    } else {
        builder
    };
    let network_types = network_types_for_ice(addrs);
    let builder = if !network_types.is_empty() {
        builder.with_network_types(network_types)
    } else {
        builder
    };
    let builder = if external_ips.is_empty() {
        builder
    } else {
        let candidate_type = match external_ip_type {
            api::webrtc::IceExternalIpType::Host => {
                rtc::peer_connection::transport::RTCIceCandidateType::Host
            }
            api::webrtc::IceExternalIpType::Srflx => {
                rtc::peer_connection::transport::RTCIceCandidateType::Srflx
            }
        };
        builder.with_nat_1to1_ips(external_ips.to_vec(), candidate_type)
    };
    builder.build()
}

pub fn apply_ice_addrs(
    builder: PeerConnectionBuilder,
    addrs: &api::webrtc::IceClientAddrs,
) -> PeerConnectionBuilder {
    let builder = if !addrs.udp.is_empty() {
        builder.with_udp_addrs(addrs.udp.clone())
    } else {
        builder
    };
    if !addrs.tcp.is_empty() {
        builder.with_tcp_addrs(addrs.tcp.clone())
    } else {
        builder
    }
}

pub async fn setup_connection(
    peer: Arc<dyn PeerConnection>,
    client: &mut Client,
    gather_complete: Arc<Notify>,
) -> Result<RTCSessionDescription> {
    let offer = peer.create_offer(None).await?;
    debug!("WebRTC offer created");

    peer.set_local_description(offer).await?;

    let local_desc = wait_for_local_ice_candidate(peer.clone(), gather_complete).await?;
    info!(
        "WebRTC local SDP offer summary:\n{}",
        summarize_sdp(&local_desc.sdp)
    );

    let (answer, ice_servers) = client.wish(local_desc.sdp).await?;
    info!(
        "WebRTC remote SDP answer summary:\n{}",
        summarize_sdp(&answer.sdp)
    );

    debug!("ICE servers from response: {:?}", ice_servers);

    let new_config = RTCConfigurationBuilder::new()
        .with_ice_servers(ice_servers)
        .build();
    peer.set_configuration(new_config).await?;
    debug!("ICE configuration updated");

    peer.set_remote_description(answer.clone())
        .await
        .map_err(|error| anyhow!(format!("{:?}: {}", error, error)))?;

    debug!("Remote description set successfully");
    Ok(answer)
}

async fn wait_for_local_ice_candidate(
    peer: Arc<dyn PeerConnection>,
    gather_complete: Arc<Notify>,
) -> Result<RTCSessionDescription> {
    // Wait for ICE gathering to complete so the offer carries srflx/relay
    // candidates, not just the host candidates that win the race to appear
    // first (live777#499).  The deadline bounds the wait when a STUN/TURN
    // server is unreachable and gathering stalls; partial candidates are
    // still better than none.
    let deadline = tokio::time::sleep(OFFER_ICE_CANDIDATE_TIMEOUT);
    tokio::pin!(deadline);

    let description = tokio::select! {
        _ = gather_complete.notified() => {
            peer.local_description().await
        }
        _ = &mut deadline => {
            let description = peer.local_description().await;
            if let Some(desc) = &description
                && sdp_has_ice_candidate(&desc.sdp)
            {
                warn!(
                    "ICE candidate gathering timed out after {}ms, using partial description",
                    OFFER_ICE_CANDIDATE_TIMEOUT.as_millis()
                );
            }
            description
        }
    };

    match description {
        Some(desc) if sdp_has_ice_candidate(&desc.sdp) => Ok(desc),
        Some(desc) => Err(anyhow!(
            "WHIP local SDP offer has no ICE candidates:\n{}",
            summarize_sdp(&desc.sdp)
        )),
        None => Err(anyhow!(
            "WHIP local SDP offer has no ICE candidates: no local description"
        )),
    }
}

fn sdp_has_ice_candidate(sdp: &str) -> bool {
    sdp.lines().any(|line| line.starts_with("a=candidate:"))
}

pub fn summarize_sdp(sdp: &str) -> String {
    let mut lines = Vec::new();
    for line in sdp.lines() {
        if line.starts_with("m=")
            || line.starts_with("a=rtpmap:")
            || line.starts_with("a=fmtp:")
            || line.starts_with("a=sendonly")
            || line.starts_with("a=recvonly")
            || line.starts_with("a=sendrecv")
            || line.starts_with("a=inactive")
            || line.starts_with("a=setup:")
            || line.starts_with("a=fingerprint:")
            || line.starts_with("a=ice-ufrag:")
            || line.starts_with("a=ice-pwd:")
            || line.starts_with("a=rtcp-mux")
            || line.starts_with("a=candidate:")
        {
            lines.push(line.to_string());
        }
    }

    if lines.is_empty() {
        "<no relevant SDP lines>".to_string()
    } else {
        lines.join("\n")
    }
}

pub fn create_event_handler(
    ct: CancellationToken,
    gather_complete: Arc<Notify>,
) -> Arc<dyn PeerConnectionEventHandler> {
    Arc::new(Handler {
        ct,
        gather_complete,
    })
}

#[derive(Clone)]
struct Handler {
    ct: CancellationToken,
    gather_complete: Arc<Notify>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        warn!("Connection state changed: {}", state);
        match state {
            RTCPeerConnectionState::Failed => {
                self.ct.cancel();
                warn!("Connection closed due to failure");
            }
            RTCPeerConnectionState::Closed => {
                self.ct.cancel();
                info!("Connection closed normally");
            }
            _ => debug!("Connection state: {}", state),
        }
    }

    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            info!("ICE gathering complete");
            self.gather_complete.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use webrtc::peer_connection::{MediaEngine, PeerConnectionBuilder, Registry};

    #[test]
    fn mdns_is_disabled_only_by_explicit_opt_in() {
        let udp_only = api::webrtc::IceClientAddrs::loopback_udp();
        assert_eq!(
            setting_engine_with_options(false, &udp_only)
                .multicast_dns()
                .mode,
            MulticastDnsMode::QueryOnly
        );
        assert_eq!(
            setting_engine_with_options(true, &udp_only)
                .multicast_dns()
                .mode,
            MulticastDnsMode::Disabled
        );
    }

    #[test]
    fn setting_engine_configures_network_types_from_ice_addrs() {
        let tcp_only = api::webrtc::IceClientAddrs::loopback_tcp();
        let tcp_types = network_types_for_ice(&tcp_only);
        assert!(!tcp_types.contains(&NetworkType::Udp4));
        assert!(tcp_types.contains(&NetworkType::Tcp4));
        assert!(tcp_types.contains(&NetworkType::Tcp6));

        let both = api::webrtc::IceClientAddrs {
            udp: vec!["127.0.0.1:0".parse().unwrap()],
            tcp: vec!["127.0.0.1:0".parse().unwrap()],
        };
        let both_types = network_types_for_ice(&both);
        assert!(both_types.contains(&NetworkType::Udp4));
        assert!(both_types.contains(&NetworkType::Tcp4));
    }

    #[tokio::test]
    async fn offer_sdp_does_not_advertise_unspecified_candidate_addr() {
        // Host candidates only: no ICE servers needed for a loopback offer.
        let builder = PeerConnectionBuilder::new()
            .with_media_engine(MediaEngine::default())
            .with_interceptor_registry(Registry::new());
        let config = RTCConfigurationBuilder::new().build();
        let gather_complete = Arc::new(Notify::new());
        let peer = builder
            .with_configuration(config)
            .with_handler(create_event_handler(
                CancellationToken::new(),
                gather_complete.clone(),
            ))
            .with_udp_addrs(
                api::webrtc::resolve_webrtc_ice_client_addrs(&["0.0.0.0:0".to_string()])
                    .unwrap()
                    .udp,
            )
            .build()
            .await
            .unwrap();

        let peer: Arc<dyn PeerConnection> = Arc::new(peer);
        peer.create_data_channel("ice-candidate-test", None)
            .await
            .unwrap();

        let offer = peer.create_offer(None).await.unwrap();
        peer.set_local_description(offer).await.unwrap();
        let local_desc = wait_for_local_ice_candidate(peer, gather_complete)
            .await
            .unwrap();

        assert!(
            local_desc.sdp.contains(" 127.0.0.1 "),
            "expected loopback ICE candidate in SDP:\n{}",
            summarize_sdp(&local_desc.sdp)
        );
        assert!(
            !local_desc.sdp.contains(" 0.0.0.0 "),
            "unspecified ICE candidate leaked into SDP:\n{}",
            summarize_sdp(&local_desc.sdp)
        );
    }

    #[test]
    fn sdp_candidate_detection_checks_actual_candidate_lines() {
        assert!(sdp_has_ice_candidate(
            "v=0\na=candidate:1 1 udp 1 127.0.0.1 1 typ host\n"
        ));
        assert!(!sdp_has_ice_candidate("v=0\na=end-of-candidates\n"));
    }

    #[test]
    fn sdp_summary_keeps_connection_relevant_lines() {
        let summary = summarize_sdp(
            "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 9\r\na=rtpmap:9 G722/8000\r\na=sendonly\r\na=ice-ufrag:abc\r\na=candidate:1 1 udp 1 127.0.0.1 1 typ host\r\na=msid:ignored\r\n",
        );

        assert!(summary.contains("m=audio"));
        assert!(summary.contains("a=rtpmap:9 G722/8000"));
        assert!(summary.contains("a=ice-ufrag:abc"));
        assert!(summary.contains("a=candidate:1"));
        assert!(!summary.contains("msid"));
    }
}
