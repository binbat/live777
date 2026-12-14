use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use std::process::ExitStatus;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

pub mod core;
mod input;
mod track;
mod webrtc;

use crate::transport;
use crate::utils::shutdown::graceful_shutdown;
use crate::utils::stats::start_stats_monitor;
use ::webrtc::peer_connection::RTCIceServer;
use cli::create_child;
use libwish::Client;

pub use core::format_ice_stats;
pub use input::InputSource;
pub(crate) use webrtc::log_rtcp_feedback_packet;
pub use webrtc::setup_whip_peer;

/// `ice_servers` selects the ICE servers used for gathering the offer; an
/// empty list means host candidates only (loopback setups). For `synth://`
/// inputs it is the default ICE server list, overridable with the URL's `ice`
/// query parameter.
///
/// `cable_url` (`udp://<listen>?host=<target>&port=<port>`) creates the
/// DataChannel on the publish session — joining the matching cable on a
/// liveion server — and bridges it to UDP both ways. It is
/// opt-in because it adds an `m=application` section to the WHIP offer.
#[allow(clippy::too_many_arguments)]
pub async fn into(
    ct: CancellationToken,
    target_url: String,
    whip_url: String,
    token: Option<String>,
    command: Option<String>,
    cable_url: Option<String>,
    cable_label: String,
    ice_servers: Vec<RTCIceServer>,
    ice_udp_addrs: Vec<std::net::SocketAddr>,
) -> Result<()> {
    info!("Starting WHIP session: {}", target_url);

    // Synthetic input: generate frames in-process and publish them directly,
    // bypassing the RTP/RTSP input bridge entirely.
    #[cfg(feature = "rsmpeg")]
    if let Some(publisher) = crate::whipsynth::publisher_from_input(
        &target_url,
        whip_url.clone(),
        token.clone(),
        ice_servers.clone(),
        ice_udp_addrs.clone(),
    )? {
        if command.is_some() {
            anyhow::bail!("--command is not supported with a synthetic input");
        }
        match publisher.run(ct).await? {
            crate::whipsynth::PublishOutcome::Completed(stats) => {
                info!(
                    packets_sent = stats.packets_sent,
                    bytes_sent = stats.bytes_sent,
                    nack_count = stats.nack_count,
                    pli_count = stats.pli_count,
                    "Synthetic WHIP session ended"
                );
            }
            // Cancelled before connecting is a clean stop, not an error.
            crate::whipsynth::PublishOutcome::Cancelled => {
                info!("Synthetic WHIP session cancelled before connecting");
            }
        }
        return Ok(());
    }

    // Without the rsmpeg feature a synth:// input would otherwise fall
    // through to the RTP path and fail with a misleading SDP-file timeout.
    #[cfg(not(feature = "rsmpeg"))]
    if target_url.starts_with(&format!("{}://", crate::SCHEME_SYNTH)) {
        anyhow::bail!("synthetic input requires the rsmpeg feature");
    }

    let mut client = Client::new(
        whip_url.clone(),
        Client::get_auth_header_map(token.clone())?,
    );

    let child = Arc::new(create_child(command)?);

    let input_source = input::setup_input_source(ct.clone(), &target_url).await?;
    info!("Input source configured: {:?}", input_source.scheme());

    let (peer, video_sender, audio_sender, stats, peer_state_rx, peer_diagnostics, dc_channels) =
        webrtc::setup_whip_peer(
            &mut client,
            input_source.media_info(),
            target_url.clone(),
            cable_url.is_some(),
            cable_label,
            ice_servers,
            ice_udp_addrs,
        )
        .await?;
    info!("WHIP peer setup completed; waiting for WebRTC connection");

    // Start DataChannel <-> UDP forwarding if cable_url is configured. Like
    // on the WHEP side (`crate::whep::from`), the bridge runs on a
    // session-scoped token: it stops — releasing its UDP listen port — when
    // this session ends (any exit path, see `_session_guard`), so an
    // in-process reconnect can rebind the same port immediately.
    let session_ct = ct.child_token();
    let _session_guard = crate::datachannel::CancelOnDrop(session_ct.clone());
    let channel_handle =
        if let (Some(url), Some((dc_recv_rx, dc_send_tx))) = (cable_url, dc_channels) {
            debug!("Starting DataChannel <-> UDP forwarding: {}", url);
            Some(
                crate::datachannel::spawn_channel(url, dc_recv_rx, dc_send_tx, session_ct.clone())
                    .await?,
            )
        } else {
            None
        };

    core::wait_for_peer_connected(
        peer.clone(),
        peer_state_rx.clone(),
        peer_diagnostics.clone(),
    )
    .await?;
    info!("WebRTC peer connection connected");

    start_stats_monitor(ct.clone(), peer.clone(), stats.clone()).await;

    let stats_clone = stats.clone();
    let ct_clone = ct.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(10));

        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let summary = stats_clone.get_summary().await;
                    info!("{}", summary.format());
                }
                _ = ct_clone.cancelled() => {
                    info!("Stats reporter shutting down");
                    let final_summary = stats_clone.get_summary().await;
                    info!("Final Statistics:\n{}", final_summary.format());
                    break;
                }
            }
        }
    });

    transport::connect_input_to_webrtc(
        ct.clone(),
        input_source,
        video_sender.clone(),
        audio_sender.clone(),
        peer.clone(),
    )
    .await?;

    info!("Input connected to WebRTC");

    let result = if child.as_ref().is_some() {
        tokio::select! {
            _ = ct.cancelled() => {
                graceful_shutdown("WHIP", &mut client, peer).await;
                Ok(())
            }
            result = core::wait_for_unexpected_peer_end(peer.clone(), peer_state_rx, peer_diagnostics) => {
                ct.cancel();
                graceful_shutdown("WHIP", &mut client, peer).await;
                result
            }
            status = wait_for_child_exit(child.clone()) => {
                let status = status?;
                info!("Child process exited with status: {:?}", status);
                ct.cancel();
                graceful_shutdown("WHIP", &mut client, peer).await;
                Err(anyhow!("WHIP child process exited before shutdown: {status}"))
            }
        }
    } else {
        tokio::select! {
            _ = ct.cancelled() => {
                graceful_shutdown("WHIP", &mut client, peer).await;
                Ok(())
            }
            result = core::wait_for_unexpected_peer_end(peer.clone(), peer_state_rx, peer_diagnostics) => {
                ct.cancel();
                graceful_shutdown("WHIP", &mut client, peer).await;
                result
            }
        }
    };

    // Stop the channel bridge and wait for its listen socket to be released
    // before returning, so a reconnect can rebind the same port immediately.
    session_ct.cancel();
    if let Some(handle) = channel_handle {
        let _ = handle.await;
    }

    result
}

async fn wait_for_child_exit(child: Arc<Option<cli::ChildGuard>>) -> Result<ExitStatus> {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;

        if let Some(child_guard_wrapper) = child.as_ref() {
            let status = child_guard_wrapper
                .lock()
                .map_err(|_| anyhow!("WHIP child process mutex poisoned"))?
                .try_wait()?;
            if let Some(status) = status {
                return Ok(status);
            }
        }
    }
}
