//! WHEP subscribe loadtest: N concurrent subscribers on one stream, exercising
//! the SFU's fan-out path. Each session drains the received WebRTC RTP tracks
//! internally and counts packets/bytes; it does not decode or forward media to
//! UDP, so the per-session overhead stays low.
//!
//! Optionally, a single rotating verifier decodes one session at a time with
//! rsmpeg/FFmpeg (requires the `rsmpeg` feature): every `verify_window` the
//! decoder switches to the next live session, so decode cost stays constant
//! regardless of the session count while coverage approaches all sessions over
//! a long run.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow};
use libwish::Client;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use tracing::info;
use webrtc::peer_connection::{RTCIceServer, RTCPeerConnectionState};

#[cfg(feature = "rsmpeg")]
use std::{future::Future, pin::Pin};

use super::{LoadtestConfig, LoadtestStats, SessionMetrics, SessionOutcome, run_sessions};
use crate::utils::shutdown::graceful_shutdown;

/// Grace period for a transient `Disconnected` state: ICE connectivity loss
/// may recover on its own, so only a disconnection that outlives the grace
/// period (or a `Failed`/`Closed` state) ends the session.
const DISCONNECTED_GRACE: Duration = Duration::from_secs(5);

/// Grace period after setup completes during which a stop with zero received
/// packets still counts as cancelled rather than failed: media should flow
/// immediately once subscribed, so a short grace distinguishes "cancelled
/// right after setup" from "SFU never forwarded media".
const MEDIA_FLOW_GRACE: Duration = Duration::from_secs(2);

/// Capacity of the channel carrying RTP packets from the currently verified
/// session to the decoder task.
#[cfg(feature = "rsmpeg")]
const VERIFY_CHANNEL_CAPACITY: usize = 1024;

/// Parameters shared by all subscribe sessions.
#[derive(Debug, Clone)]
pub struct WhepLoadParams {
    /// WHEP endpoint of the published stream, e.g. `http://localhost:7777/whep/live`.
    /// A publisher must be running on that stream (e.g. `livewrk whip`; note
    /// that the whip subcommand appends a `-N` suffix to the last path
    /// segment).
    pub whep_url: String,
    pub token: Option<String>,
    /// ICE servers used for gathering the offer; an empty list means host
    /// candidates only (loopback setups).
    pub ice_servers: Vec<RTCIceServer>,
    /// Local UDP/TCP bind addresses ICE binds to; empty means auto-discovered
    /// interface UDP addresses.
    pub ice_addrs: api::webrtc::IceClientAddrs,
    /// When set, a single rotating verifier decodes one session at a time and
    /// switches to the next live session every interval. Requires the
    /// `rsmpeg` feature.
    pub verify_window: Option<Duration>,
    /// Negotiate a DataChannel/SCTP control channel for each WHEP session.
    /// `false` (the CLI default) avoids negotiating an unused SCTP/DataChannel
    /// association during media-only fan-out tests.
    pub control_channel: bool,
}

fn peer_options(
    params: &WhepLoadParams,
    progress: crate::whep::WhepSessionProgress,
) -> crate::whep::WhepPeerOptions {
    crate::whep::WhepPeerOptions {
        ice_servers: params.ice_servers.clone(),
        ice_addrs: params.ice_addrs.clone(),
        control_channel: params.control_channel,
        progress: Some(progress),
        ..Default::default()
    }
}

/// Aggregate stats of the rotating decode verifier.
#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct VerifyStats {
    /// Windows that ran to completion; windows cut short by shutdown are not
    /// counted.
    pub windows_total: u64,
    /// Windows that decoded at least one valid frame.
    pub windows_ok: u64,
    /// Windows that decoded nothing or hit a decoder error.
    pub windows_failed: u64,
    /// Total frames decoded across all windows.
    pub frames_decoded: u64,
    /// Sessions that completed at least one window.
    pub sessions_covered: BTreeSet<usize>,
    /// Sessions with at least one failed window.
    pub sessions_failed: BTreeSet<usize>,
    /// Verification was disabled because this build cannot decode the codec.
    #[serde(skip)]
    pub unsupported: bool,
    /// Why verification produced no windows (e.g. an unsupported codec).
    pub note: Option<String>,
    /// Error of the most recent failed window.
    pub last_error: Option<String>,
}

/// Collect subscriber and optional verifier stats without applying acceptance
/// rules, so callers can report even an all-failed run.
pub async fn collect(
    config: &LoadtestConfig,
    params: WhepLoadParams,
    ct: CancellationToken,
) -> Result<(LoadtestStats, Option<VerifyStats>)> {
    let session_ct = ct.child_token();
    let verifier = VerifierHandle::start(params.verify_window, &session_ct)?;
    let session_verify = verifier.session_verify();

    let progresses: Arc<std::sync::Mutex<Vec<crate::whep::WhepSessionProgress>>> =
        Default::default();
    let progresses_ref = progresses.clone();

    let run_ct = session_ct.clone();
    let sessions = async {
        let mut result = run_sessions(config, session_ct.clone(), move |i| {
            let params = params.clone();
            let verify = session_verify.clone();
            let run_ct = run_ct.child_token();
            let progress = crate::whep::WhepSessionProgress::default();
            progresses_ref
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(progress.clone());
            async move { run_one(i, params, verify, run_ct, progress).await }
        })
        .await;
        session_ct.cancel();
        if let Ok(stats) = &mut result {
            let list = progresses.lock().unwrap_or_else(|e| e.into_inner());
            let (mut peer, mut sdp, mut ice, mut pkt) = (0u64, 0u64, 0u64, 0u64);
            for p in list.iter() {
                let snap = p.snapshot();
                peer += u64::from(crate::whep::WhepSessionProgress::reached_in(
                    snap,
                    crate::whep::WhepSessionStage::PeerCreated,
                ));
                sdp += u64::from(crate::whep::WhepSessionProgress::reached_in(
                    snap,
                    crate::whep::WhepSessionStage::SdpExchanged,
                ));
                ice += u64::from(crate::whep::WhepSessionProgress::reached_in(
                    snap,
                    crate::whep::WhepSessionStage::IceConnected,
                ));
                pkt += u64::from(crate::whep::WhepSessionProgress::reached_in(
                    snap,
                    crate::whep::WhepSessionStage::FirstPacket,
                ));
            }
            stats.sessions_peer_created = Some(peer);
            stats.sessions_sdp_exchanged = Some(sdp);
            stats.sessions_ice_connected = Some(ice);
            stats.sessions_first_packet = Some(pkt);
            info!(
                sessions_peer_created = peer,
                sessions_sdp_exchanged = sdp,
                sessions_ice_connected = ice,
                sessions_first_packet = pkt,
                "WHEP loadtest stage summary"
            );
        }
        result
    };
    // The verifier is a directly owned future, not a spawned task. If collect
    // is dropped, its active decode worker is dropped and reaped in the same
    // unwind instead of being left behind in a detached verifier task.
    let (result, verify_stats) = tokio::join!(sessions, verifier.finish());
    let stats = result?;
    Ok((stats, verify_stats))
}

async fn run_one(
    index: usize,
    params: WhepLoadParams,
    verify: Option<SessionVerify>,
    ct: CancellationToken,
    progress: crate::whep::WhepSessionProgress,
) -> (SessionMetrics, Result<SessionOutcome>) {
    let packets = Arc::new(AtomicU64::new(0));
    let bytes = Arc::new(AtomicU64::new(0));

    let (connected_duration, result) = run_session(
        index,
        &params,
        verify,
        ct,
        packets.clone(),
        bytes.clone(),
        progress,
    )
    .await;

    // Metrics are returned even on failure so traffic from sessions that die
    // mid-run still counts towards the aggregate.
    let metrics = SessionMetrics {
        packets: packets.load(Ordering::Relaxed),
        bytes: bytes.load(Ordering::Relaxed),
        connected_duration,
        ..Default::default()
    };
    (metrics, result)
}

async fn run_session(
    index: usize,
    params: &WhepLoadParams,
    verify: Option<SessionVerify>,
    ct: CancellationToken,
    packets: Arc<AtomicU64>,
    bytes: Arc<AtomicU64>,
    progress: crate::whep::WhepSessionProgress,
) -> (Duration, Result<SessionOutcome>) {
    const MEDIA_CHANNEL_CAPACITY: usize = 512;

    let (video_tx, video_rx) = mpsc::channel::<Vec<u8>>(MEDIA_CHANNEL_CAPACITY);
    let (audio_tx, audio_rx) = mpsc::channel::<Vec<u8>>(MEDIA_CHANNEL_CAPACITY);
    let codec_info = Arc::new(tokio::sync::Mutex::new(rtsp::CodecInfo::new()));
    let (state_tx, state_rx) = watch::channel(RTCPeerConnectionState::New);
    let (video_mime_tx, mut video_mime_rx) = watch::channel(None::<String>);

    let auth = match Client::get_auth_header_map(params.token.clone()) {
        Ok(auth) => auth,
        Err(e) => return (Duration::ZERO, Err(e)),
    };
    let mut client = Client::new(params.whep_url.clone(), auth);
    let peer_ct = ct.child_token();

    let (peer, _answer, _stats, mut dc_recv_rx, _dc_send_tx) = match crate::whep::setup_whep_peer(
        peer_ct.clone(),
        &mut client,
        video_tx,
        audio_tx,
        codec_info,
        peer_options(params, progress),
        Some(state_tx),
        verify.is_some().then_some(video_mime_tx),
    )
    .await
    {
        Ok(parts) => parts,
        Err(_) if ct.is_cancelled() => {
            return (Duration::ZERO, Ok(SessionOutcome::Cancelled));
        }
        Err(e) => return (Duration::ZERO, Err(e)),
    };

    // The media path is ready: connected time starts here.
    let connected_at = std::time::Instant::now();

    if let Some(verify) = &verify {
        // Report the negotiated video codec to the verifier once the track
        // announces it; all sessions subscribe to the same stream, so one
        // shared value is enough.
        let mime_tx = verify.mime_tx.clone();
        let mime_ct = peer_ct.clone();
        tokio::spawn(async move {
            loop {
                if let Some(mime) = video_mime_rx.borrow().clone() {
                    let _ = mime_tx.send(Some(mime));
                    break;
                }
                tokio::select! {
                    changed = video_mime_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                    // Tied to the session so it cannot outlive it (audio-only
                    // stream or early peer error).
                    _ = mime_ct.cancelled() => break,
                }
            }
        });
    }

    // The data-channel receive side has no consumer in the loadtest; drain it
    // until the channel closes so a publisher with data-channel traffic
    // cannot grow the unbounded channel. Exits with the session.
    {
        let drain_ct = peer_ct.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    msg = dc_recv_rx.recv() => {
                        if msg.is_none() {
                            break;
                        }
                    }
                    _ = drain_ct.cancelled() => break,
                }
            }
        });
    }

    // Only fully set-up sessions may be picked by the verifier; the guard
    // unregisters on every exit path.
    let active_guard = verify
        .as_ref()
        .map(|v| ActiveGuard::register(&v.active, index));

    let video_handle = tokio::spawn(drain_video(
        index,
        video_rx,
        packets.clone(),
        bytes.clone(),
        verify,
        peer_ct.clone(),
    ));
    let audio_handle = tokio::spawn(drain_media(
        "audio",
        audio_rx,
        packets.clone(),
        bytes.clone(),
        peer_ct.clone(),
    ));

    let stop_reason = wait_for_stop(ct.clone(), peer_ct.clone(), state_rx).await;
    // Capture the Location ID before teardown to correlate this client's
    // failure with the matching Live777 subscriber state transitions.
    let session_id = client
        .session_url
        .as_deref()
        .and_then(|url| url.split('?').next())
        .and_then(|url| url.rsplit('/').next())
        .filter(|id| !id.is_empty())
        .unwrap_or("unknown")
        .to_owned();
    // Unregister before teardown so the verifier cannot pick a session that
    // is already shutting down.
    drop(active_guard);
    // Connected time stops when the session is asked to stop, before the
    // teardown budget, so it measures actual connected time.
    let connected_duration = connected_at.elapsed();
    peer_ct.cancel();
    graceful_shutdown("WHEP loadtest", &mut client, peer).await;
    let drains = tokio::join!(video_handle, audio_handle);
    // A panicking drain task must not fail the session, but keep the signal.
    for (kind, result) in [("video", drains.0), ("audio", drains.1)] {
        if let Err(e) = result {
            tracing::warn!(kind, error = ?e, "WHEP loadtest media drain task failed");
        }
    }

    let packets = packets.load(Ordering::Relaxed);
    let bytes = bytes.load(Ordering::Relaxed);
    if let StopReason::PeerEnded(state) = stop_reason {
        return (
            connected_duration,
            Err(anyhow!(
                "WHEP subscriber peer ended unexpectedly: state={state}, session={session_id}, packets={packets}, bytes={bytes}, url={}",
                params.whep_url
            )),
        );
    }
    if packets == 0 {
        // Within the media-flow grace this is a cancellation right after
        // setup, not a broken pipeline.
        if connected_duration < MEDIA_FLOW_GRACE {
            return (connected_duration, Ok(SessionOutcome::Cancelled));
        }
        return (
            connected_duration,
            Err(anyhow!(
                "WHEP subscriber received no media packets: session={session_id}, url={}",
                params.whep_url
            )),
        );
    }

    (connected_duration, Ok(SessionOutcome::Connected))
}

/// Drain the video track, counting packets/bytes. While this session holds
/// the verification token, packets are additionally forwarded to the rotating
/// verifier's decoder.
///
/// `ct` fires at session teardown: the channel senders live in the peer
/// connection's event handler, whose lifetime is not tied to teardown, so the
/// drains exit on the token instead of waiting for every sender to drop.
async fn drain_video(
    index: usize,
    mut rx: mpsc::Receiver<Vec<u8>>,
    packets: Arc<AtomicU64>,
    bytes: Arc<AtomicU64>,
    verify: Option<SessionVerify>,
    ct: CancellationToken,
) {
    let Some(verify) = verify else {
        drain_media("video", rx, packets, bytes, ct).await;
        return;
    };
    let mut target_rx = verify.target_rx;
    let verify_tx = verify.verify_tx;

    loop {
        tokio::select! {
            packet = rx.recv() => {
                let Some(packet) = packet else { break };
                packets.fetch_add(1, Ordering::Relaxed);
                bytes.fetch_add(packet.len() as u64, Ordering::Relaxed);
                if *target_rx.borrow() == Some(index) {
                    // The decoder is the only consumer and runs at its own
                    // pace; when it backs up, drop rather than stall the drain.
                    // The tag lets the verifier drop stale packets from a
                    // previously targeted session after a rotation.
                    let _ = verify_tx.try_send((index, packet));
                }
            }
            changed = target_rx.changed() => {
                if changed.is_err() {
                    // The verifier is gone (the run is ending); keep draining
                    // so the traffic counters stay accurate.
                    drain_media("video", rx, packets, bytes, ct).await;
                    return;
                }
            }
            _ = ct.cancelled() => break,
        }
    }

    info!(kind = "video", "WHEP loadtest media drain stopped");
}

async fn drain_media(
    kind: &'static str,
    mut rx: mpsc::Receiver<Vec<u8>>,
    packets: Arc<AtomicU64>,
    bytes: Arc<AtomicU64>,
    ct: CancellationToken,
) {
    loop {
        tokio::select! {
            packet = rx.recv() => {
                let Some(packet) = packet else { break };
                packets.fetch_add(1, Ordering::Relaxed);
                bytes.fetch_add(packet.len() as u64, Ordering::Relaxed);
            }
            _ = ct.cancelled() => break,
        }
    }

    info!(kind, "WHEP loadtest media drain stopped");
}

/// Per-session handle to the rotating verifier. Sessions consult `target_rx`
/// per packet and forward to `verify_tx` only while targeted, so at most one
/// session feeds the decoder at any time. Packets carry the sender's session
/// index so the verifier can drop stragglers from the previous target after
/// a rotation instead of feeding a foreign sequence space to the decoder.
#[derive(Clone)]
struct SessionVerify {
    target_rx: watch::Receiver<Option<usize>>,
    verify_tx: mpsc::Sender<(usize, Vec<u8>)>,
    active: Arc<std::sync::Mutex<BTreeSet<usize>>>,
    mime_tx: Arc<watch::Sender<Option<String>>>,
}

/// Registers a session as verifiable on creation and unregisters on drop.
struct ActiveGuard {
    active: Arc<std::sync::Mutex<BTreeSet<usize>>>,
    index: usize,
}

impl ActiveGuard {
    fn register(active: &Arc<std::sync::Mutex<BTreeSet<usize>>>, index: usize) -> Self {
        // Tolerate poisoning (like Drop does): a panicking session task must
        // not cascade-abort the whole run.
        active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(index);
        Self {
            active: Arc::clone(active),
            index,
        }
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        if let Ok(mut active) = self.active.lock() {
            active.remove(&self.index);
        }
    }
}

/// Owns the verifier future; created by [`run`] when verification is enabled.
struct VerifierHandle {
    #[cfg(feature = "rsmpeg")]
    inner: Option<VerifierInner>,
}

#[cfg(feature = "rsmpeg")]
struct VerifierInner {
    session: SessionVerify,
    future: Pin<Box<dyn Future<Output = VerifyStats> + Send>>,
}

impl VerifierHandle {
    #[cfg(feature = "rsmpeg")]
    fn start(window: Option<Duration>, parent_ct: &CancellationToken) -> Result<Self> {
        let Some(window) = window else {
            return Ok(Self { inner: None });
        };
        let (target_tx, target_rx) = watch::channel(None);
        let (verify_tx, verify_rx) = mpsc::channel(VERIFY_CHANNEL_CAPACITY);
        let active = Arc::new(std::sync::Mutex::new(BTreeSet::new()));
        let (mime_tx, mime_rx) = watch::channel(None::<String>);
        let ct = parent_ct.child_token();
        let future = Box::pin(run_verifier(
            verify_rx,
            target_tx,
            Arc::clone(&active),
            mime_rx,
            window,
            ct,
        ));
        Ok(Self {
            inner: Some(VerifierInner {
                session: SessionVerify {
                    target_rx,
                    verify_tx,
                    active,
                    mime_tx: Arc::new(mime_tx),
                },
                future,
            }),
        })
    }

    #[cfg(not(feature = "rsmpeg"))]
    fn start(window: Option<Duration>, _parent_ct: &CancellationToken) -> Result<Self> {
        if window.is_some() {
            anyhow::bail!(
                "WHEP decode verification requires the `rsmpeg` feature; rebuild with --features rsmpeg"
            );
        }
        Ok(Self {})
    }

    fn session_verify(&self) -> Option<SessionVerify> {
        #[cfg(feature = "rsmpeg")]
        if let Some(inner) = &self.inner {
            return Some(inner.session.clone());
        }
        None
    }

    async fn finish(self) -> Option<VerifyStats> {
        #[cfg(feature = "rsmpeg")]
        if let Some(inner) = self.inner {
            return Some(inner.future.await);
        }
        None
    }
}

/// The verifier loop: wait for the negotiated codec, then decode one live
/// session per window in round-robin order until shutdown.
#[cfg(feature = "rsmpeg")]
async fn run_verifier(
    mut verify_rx: mpsc::Receiver<(usize, Vec<u8>)>,
    target_tx: watch::Sender<Option<usize>>,
    active: Arc<std::sync::Mutex<BTreeSet<usize>>>,
    mut mime_rx: watch::Receiver<Option<String>>,
    window: Duration,
    ct: CancellationToken,
) -> VerifyStats {
    let mut stats = VerifyStats::default();

    // All sessions subscribe to the same stream, so the first negotiated
    // codec applies to every window.
    let mime = loop {
        if let Some(mime) = mime_rx.borrow().clone() {
            break mime;
        }
        tokio::select! {
            _ = ct.cancelled() => {
                stats.note = Some("no video track announced a codec".to_string());
                return stats;
            }
            changed = mime_rx.changed() => {
                if changed.is_err() {
                    // Every session went away without announcing a video codec
                    // (e.g. an audio-only stream, or the mime reporting task
                    // died early).
                    stats.note = Some("no video track announced a codec".to_string());
                    return stats;
                }
            }
        }
    };

    if !crate::probe::decoder::supports_mime(&mime) {
        tracing::warn!(%mime, "decode verifier does not support this codec, verification disabled");
        stats.unsupported = true;
        stats.note = Some(format!(
            "codec {mime} is not supported by the decode verifier"
        ));
        return stats;
    }

    info!(%mime, ?window, "WHEP decode verifier started");

    let mut cursor = 0usize;
    loop {
        let Some(index) = pick_next_active(&active, &mut cursor, &ct).await else {
            break;
        };

        // Switch the target first, then drop stragglers from the previously
        // verified session: its drain task may not have observed the switch
        // yet, and anything still queued belongs to the old session's
        // sequence space. Packets that race in afterwards are dropped by tag
        // inside the decode window.
        let _ = target_tx.send(Some(index));
        while verify_rx.try_recv().is_ok() {}

        match decode_window(&mime, &mut verify_rx, index, window, &ct).await {
            WindowOutcome::Cancelled => break,
            WindowOutcome::WorkerStartFailed(error) => {
                stats.windows_total += 1;
                stats.sessions_covered.insert(index);
                stats.windows_failed += 1;
                stats.sessions_failed.insert(index);
                stats.last_error = Some(format!("session {index}: {error:#}"));
                tracing::warn!(
                    session = index,
                    error = ?error,
                    "decode worker start failed; stopping verifier"
                );
                break;
            }
            WindowOutcome::Done(result) => {
                stats.windows_total += 1;
                stats.sessions_covered.insert(index);
                match result {
                    Ok((width, height, frames)) if frames > 0 && width > 0 && height > 0 => {
                        stats.windows_ok += 1;
                        stats.frames_decoded += u64::from(frames);
                        tracing::debug!(session = index, frames, width, height, "verify window ok");
                    }
                    Ok((_, _, frames)) => {
                        stats.windows_failed += 1;
                        stats.sessions_failed.insert(index);
                        stats.last_error = Some(format!(
                            "session {index}: decoded {frames} frames in {window:?}"
                        ));
                        tracing::warn!(session = index, frames, "verify window failed");
                    }
                    Err(e) => {
                        stats.windows_failed += 1;
                        stats.sessions_failed.insert(index);
                        stats.last_error = Some(format!("session {index}: {e:#}"));
                        tracing::warn!(session = index, error = ?e, "verify window failed");
                    }
                }
            }
        }
    }

    stats
}

/// Pick the next live session in round-robin order, waiting for one to appear
/// when the set is empty. Returns `None` on shutdown.
#[cfg(feature = "rsmpeg")]
async fn pick_next_active(
    active: &Arc<std::sync::Mutex<BTreeSet<usize>>>,
    cursor: &mut usize,
    ct: &CancellationToken,
) -> Option<usize> {
    loop {
        {
            // Tolerate poisoning: a panicking session task must not
            // cascade-abort the whole run.
            let active = active.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(&index) = active
                .range(*cursor..)
                .next()
                .or_else(|| active.iter().next())
            {
                *cursor = index + 1;
                return Some(index);
            }
        }
        tokio::select! {
            _ = ct.cancelled() => return None,
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
}

/// Outcome of one verification window.
#[cfg(feature = "rsmpeg")]
enum WindowOutcome {
    /// Shutdown or the end of all sessions cut the window short; it is not
    /// recorded in the stats.
    Cancelled,
    /// The worker could not be located, spawned or initialized. Retrying it in
    /// a tight loop would only produce failures and process churn.
    WorkerStartFailed(anyhow::Error),
    /// The window ran its course (or the decoder died on its own); carries
    /// the decoder result `(width, height, frames)`.
    Done(Result<(u32, u32, u32)>),
}

/// Why the packet forwarding loop of a window ended.
#[cfg(feature = "rsmpeg")]
enum ForwardEnd {
    /// The window duration elapsed; close stdin and collect the flushed result.
    Expired,
    /// Sending to the decode worker failed or the worker exited.
    DecoderFailed(anyhow::Error),
    /// Shutdown started or every session went away.
    Shutdown,
}

/// Decode the currently targeted session's packets for `window`, then report
/// what the decoder saw. Packets tagged with a different session index are
/// stragglers from a previous target and are dropped, never decoded.
#[cfg(feature = "rsmpeg")]
async fn decode_window(
    mime: &str,
    verify_rx: &mut mpsc::Receiver<(usize, Vec<u8>)>,
    target: usize,
    window: Duration,
    ct: &CancellationToken,
) -> WindowOutcome {
    /// Extra time the worker gets past the window: the first half bounds a
    /// send that is already in flight when the window expires, the second
    /// covers EOF, decoder flush, and process collection.
    const DECODER_GRACE: Duration = Duration::from_secs(2);

    use crate::probe::worker::{DecodeSummary, DecodeWorker, DecodeWorkerConfig};

    let worker_deadline = tokio::time::Instant::now() + window + DECODER_GRACE * 2;
    let mut worker = match DecodeWorker::start(
        DecodeWorkerConfig {
            mime_type: mime.to_string(),
            sprop_params: None,
        },
        ct,
        worker_deadline,
    )
    .await
    {
        Ok(worker) => worker,
        Err(_) if ct.is_cancelled() => return WindowOutcome::Cancelled,
        Err(error) => return WindowOutcome::WorkerStartFailed(error),
    };

    // `window_deadline` is what ends the window, and it is absolute, so a
    // steady packet stream cannot stretch the window. A send that is already
    // in flight when it fires still runs to completion: the send is awaited
    // inside a `select!` arm, where `sleep_until(window_deadline)` is no longer
    // polled, so the real upper bound for one window is the worker deadline
    // (window + 2 * DECODER_GRACE). That overrun is deliberate. Binding sends
    // to `window_deadline` races the window timer at the edge and randomly
    // records a healthy window as `DecoderFailed`, and cancelling a frame write
    // mid-way leaves a half-written frame in the worker pipe, which the worker
    // reports as a truncated frame instead of a clean EOF. A genuinely stuck
    // worker still fails the window: it has to stay stuck until the worker
    // deadline before the send gives up.
    let window_deadline = tokio::time::Instant::now() + window;
    let end = loop {
        tokio::select! {
            _ = ct.cancelled() => break ForwardEnd::Shutdown,
            packet = verify_rx.recv() => {
                match packet {
                    Some((session, packet)) => {
                        // Stale packet from a previously targeted session whose
                        // forwarder had not observed the target switch yet.
                        if session != target {
                            continue;
                        }
                        if let Err(error) = worker.send_rtp(&packet, ct, worker_deadline).await {
                            break ForwardEnd::DecoderFailed(error);
                        }
                    }
                    None => break ForwardEnd::Shutdown,
                }
            }
            _ = tokio::time::sleep_until(window_deadline) => break ForwardEnd::Expired,
        }
    };

    match end {
        ForwardEnd::Shutdown => {
            // Explicit drop runs the worker's synchronous kill+reap guard.
            drop(worker);
            WindowOutcome::Cancelled
        }
        ForwardEnd::DecoderFailed(_) if ct.is_cancelled() => WindowOutcome::Cancelled,
        ForwardEnd::DecoderFailed(error) => WindowOutcome::Done(Err(error)),
        ForwardEnd::Expired => match worker.finish(ct, worker_deadline).await {
            Ok(DecodeSummary::Video(decoded)) => {
                WindowOutcome::Done(Ok((decoded.width, decoded.height, decoded.frame_count)))
            }
            Ok(DecodeSummary::Audio(_)) => {
                WindowOutcome::Done(Err(anyhow!("video decode worker returned an audio result")))
            }
            Err(_) if ct.is_cancelled() => WindowOutcome::Cancelled,
            Err(error) => WindowOutcome::Done(Err(error)),
        },
    }
}

enum StopReason {
    Requested,
    PeerEnded(RTCPeerConnectionState),
}

async fn wait_for_stop(
    ct: CancellationToken,
    peer_ct: CancellationToken,
    mut state_rx: watch::Receiver<RTCPeerConnectionState>,
) -> StopReason {
    loop {
        if ct.is_cancelled() {
            return StopReason::Requested;
        }
        let state = *state_rx.borrow_and_update();
        if matches!(
            state,
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
        ) {
            return StopReason::PeerEnded(state);
        }
        if state == RTCPeerConnectionState::Disconnected {
            // Disconnected is potentially transient (ICE may recover); only
            // treat it as fatal when it outlives the grace period.
            tokio::select! {
                biased;
                _ = ct.cancelled() => return StopReason::Requested,
                _ = peer_ct.cancelled() => {
                    return StopReason::PeerEnded(*state_rx.borrow());
                }
                _ = tokio::time::sleep(DISCONNECTED_GRACE) => {
                    return StopReason::PeerEnded(RTCPeerConnectionState::Disconnected);
                }
                changed = state_rx.changed() => {
                    if changed.is_err() {
                        return StopReason::PeerEnded(*state_rx.borrow());
                    }
                    continue;
                }
            }
        }
        tokio::select! {
            biased;
            _ = ct.cancelled() => return StopReason::Requested,
            _ = peer_ct.cancelled() => {
                return StopReason::PeerEnded(*state_rx.borrow());
            }
            changed = state_rx.changed() => {
                if changed.is_err() {
                    return StopReason::PeerEnded(*state_rx.borrow());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn drain_video_forwards_packets_while_targeted() {
        let (tx, rx) = mpsc::channel(8);
        let (_target_tx, target_rx) = watch::channel(Some(0usize));
        let (verify_tx, mut verify_rx) = mpsc::channel(8);
        let verify = SessionVerify {
            target_rx,
            verify_tx,
            active: Arc::new(std::sync::Mutex::new(BTreeSet::new())),
            mime_tx: Arc::new(watch::channel(None::<String>).0),
        };
        let packets = Arc::new(AtomicU64::new(0));
        let bytes = Arc::new(AtomicU64::new(0));

        let handle = tokio::spawn(drain_video(
            0,
            rx,
            packets.clone(),
            bytes.clone(),
            Some(verify),
            CancellationToken::new(),
        ));

        tx.send(vec![1, 2, 3]).await.unwrap();
        tx.send(vec![4, 5]).await.unwrap();
        drop(tx);
        handle.await.unwrap();

        assert_eq!(packets.load(Ordering::Relaxed), 2);
        assert_eq!(bytes.load(Ordering::Relaxed), 5);
        assert_eq!(verify_rx.recv().await.unwrap(), (0, vec![1, 2, 3]));
        assert_eq!(verify_rx.recv().await.unwrap(), (0, vec![4, 5]));
    }

    #[tokio::test]
    async fn drain_video_only_counts_when_not_targeted() {
        let (tx, rx) = mpsc::channel(8);
        let (_target_tx, target_rx) = watch::channel(Some(1usize));
        let (verify_tx, mut verify_rx) = mpsc::channel(8);
        let verify = SessionVerify {
            target_rx,
            verify_tx,
            active: Arc::new(std::sync::Mutex::new(BTreeSet::new())),
            mime_tx: Arc::new(watch::channel(None::<String>).0),
        };
        let packets = Arc::new(AtomicU64::new(0));
        let bytes = Arc::new(AtomicU64::new(0));

        let handle = tokio::spawn(drain_video(
            0,
            rx,
            packets.clone(),
            bytes.clone(),
            Some(verify),
            CancellationToken::new(),
        ));

        tx.send(vec![1, 2, 3]).await.unwrap();
        drop(tx);
        handle.await.unwrap();

        assert_eq!(packets.load(Ordering::Relaxed), 1);
        assert_eq!(bytes.load(Ordering::Relaxed), 3);
        // The session was never targeted: nothing reaches the verifier and the
        // channel is closed once the drain task exits.
        assert!(verify_rx.recv().await.is_none());
    }

    #[cfg(feature = "rsmpeg")]
    #[tokio::test]
    async fn pick_next_active_round_robins() {
        let active = Arc::new(std::sync::Mutex::new(BTreeSet::from([0, 2, 5])));
        let mut cursor = 0;
        let ct = CancellationToken::new();

        assert_eq!(pick_next_active(&active, &mut cursor, &ct).await, Some(0));
        assert_eq!(pick_next_active(&active, &mut cursor, &ct).await, Some(2));
        assert_eq!(pick_next_active(&active, &mut cursor, &ct).await, Some(5));
        // Wraps around to the beginning.
        assert_eq!(pick_next_active(&active, &mut cursor, &ct).await, Some(0));
        // Removed sessions are skipped.
        active.lock().unwrap().remove(&2);
        assert_eq!(pick_next_active(&active, &mut cursor, &ct).await, Some(5));
    }

    #[cfg(feature = "rsmpeg")]
    #[tokio::test]
    async fn pick_next_active_returns_none_when_cancelled() {
        let active = Arc::new(std::sync::Mutex::new(BTreeSet::new()));
        let mut cursor = 0;
        let ct = CancellationToken::new();
        ct.cancel();
        assert_eq!(pick_next_active(&active, &mut cursor, &ct).await, None);
    }

    #[cfg(feature = "rsmpeg")]
    #[tokio::test]
    async fn unsupported_codec_disables_verification_without_failed_windows() {
        let (_verify_tx, verify_rx) = mpsc::channel(1);
        let (target_tx, _target_rx) = watch::channel(None);
        let active = Arc::new(std::sync::Mutex::new(BTreeSet::new()));
        let (_mime_tx, mime_rx) = watch::channel(Some("video/x-unknown".to_string()));
        let stats = tokio::time::timeout(
            Duration::from_secs(1),
            run_verifier(
                verify_rx,
                target_tx,
                active,
                mime_rx,
                Duration::from_millis(1),
                CancellationToken::new(),
            ),
        )
        .await
        .expect("unsupported codec did not disable verification");

        assert!(stats.unsupported);
        assert_eq!(stats.windows_total, 0);
        assert_eq!(stats.windows_failed, 0);
        assert!(stats.last_error.is_none());
        assert!(
            stats
                .note
                .as_deref()
                .is_some_and(|note| note.contains("video/x-unknown")),
            "{stats:?}"
        );
    }

    #[cfg(feature = "rsmpeg")]
    #[tokio::test]
    async fn worker_start_failure_stops_verifier_without_spinning() {
        static WORKER_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

        let _lock = WORKER_ENV_LOCK.lock().await;
        let previous = std::env::var_os("LIVE777_WHEPPROBE_BIN");
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing-whepprobe");
        unsafe {
            std::env::set_var("LIVE777_WHEPPROBE_BIN", missing);
        }

        let (_verify_tx, verify_rx) = mpsc::channel(1);
        let (target_tx, _target_rx) = watch::channel(None);
        let active = Arc::new(std::sync::Mutex::new(BTreeSet::from([0])));
        let (_mime_tx, mime_rx) = watch::channel(Some("video/vp8".to_string()));
        let stats = tokio::time::timeout(
            Duration::from_secs(1),
            run_verifier(
                verify_rx,
                target_tx,
                active,
                mime_rx,
                Duration::from_millis(1),
                CancellationToken::new(),
            ),
        )
        .await
        .expect("verifier retried a permanent worker startup error");

        match previous {
            Some(value) => unsafe { std::env::set_var("LIVE777_WHEPPROBE_BIN", value) },
            None => unsafe { std::env::remove_var("LIVE777_WHEPPROBE_BIN") },
        }
        assert_eq!(stats.windows_total, 1);
        assert_eq!(stats.windows_failed, 1);
        assert_eq!(stats.sessions_failed, BTreeSet::from([0]));
        assert!(
            stats
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("failed to spawn decode worker")),
            "{stats:?}"
        );
    }

    #[tokio::test]
    async fn wait_for_stop_prioritizes_requested_cancel() {
        let ct = CancellationToken::new();
        let peer_ct = ct.child_token();
        let (_state_tx, state_rx) = watch::channel(RTCPeerConnectionState::New);

        ct.cancel();

        assert!(matches!(
            wait_for_stop(ct, peer_ct, state_rx).await,
            StopReason::Requested
        ));
    }

    #[tokio::test]
    async fn wait_for_stop_reports_peer_terminal_state() {
        let ct = CancellationToken::new();
        let peer_ct = CancellationToken::new();
        let (state_tx, state_rx) = watch::channel(RTCPeerConnectionState::New);

        state_tx.send(RTCPeerConnectionState::Failed).unwrap();
        peer_ct.cancel();

        assert!(matches!(
            wait_for_stop(ct, peer_ct, state_rx).await,
            StopReason::PeerEnded(RTCPeerConnectionState::Failed)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_stop_tolerates_transient_disconnect() {
        let ct = CancellationToken::new();
        let peer_ct = CancellationToken::new();
        let (state_tx, state_rx) = watch::channel(RTCPeerConnectionState::Connected);

        let wait = tokio::spawn(wait_for_stop(ct.clone(), peer_ct, state_rx));

        state_tx.send(RTCPeerConnectionState::Disconnected).unwrap();
        tokio::time::sleep(DISCONNECTED_GRACE / 2).await;
        state_tx.send(RTCPeerConnectionState::Connected).unwrap();
        tokio::time::sleep(DISCONNECTED_GRACE * 2).await;
        assert!(!wait.is_finished());

        ct.cancel();
        assert!(matches!(wait.await.unwrap(), StopReason::Requested));
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_stop_fails_after_disconnect_grace() {
        let ct = CancellationToken::new();
        let peer_ct = CancellationToken::new();
        let (state_tx, state_rx) = watch::channel(RTCPeerConnectionState::Connected);

        let wait = tokio::spawn(wait_for_stop(ct, peer_ct, state_rx));

        state_tx.send(RTCPeerConnectionState::Disconnected).unwrap();
        tokio::time::sleep(DISCONNECTED_GRACE * 2).await;

        assert!(matches!(
            wait.await.unwrap(),
            StopReason::PeerEnded(RTCPeerConnectionState::Disconnected)
        ));
    }

    #[test]
    fn synthetic_subscribers_do_not_negotiate_a_control_channel() {
        let mut params = WhepLoadParams {
            whep_url: "http://example.test/whep/stream".to_string(),
            token: None,
            ice_servers: Vec::new(),
            ice_addrs: api::webrtc::IceClientAddrs::default(),
            verify_window: None,
            control_channel: false,
        };
        let options = peer_options(&params, crate::whep::WhepSessionProgress::default());
        assert!(!options.control_channel);

        params.control_channel = true;
        let enabled = peer_options(&params, crate::whep::WhepSessionProgress::default());
        assert!(enabled.control_channel);
    }

    #[test]
    fn whep_progress_snapshot_is_monotonic() {
        let progress = crate::whep::WhepSessionProgress::default();
        progress.advance(crate::whep::WhepSessionStage::IceConnected);
        let snap = progress.snapshot();
        assert!(crate::whep::WhepSessionProgress::reached_in(
            snap,
            crate::whep::WhepSessionStage::PeerCreated
        ));
        assert!(crate::whep::WhepSessionProgress::reached_in(
            snap,
            crate::whep::WhepSessionStage::SdpExchanged
        ));
        assert!(crate::whep::WhepSessionProgress::reached_in(
            snap,
            crate::whep::WhepSessionStage::IceConnected
        ));
        assert!(!crate::whep::WhepSessionProgress::reached_in(
            snap,
            crate::whep::WhepSessionStage::FirstPacket
        ));
    }

    #[tokio::test]
    async fn collect_reports_stage_counts_on_http_404() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });

        let config = LoadtestConfig {
            session_count: 2,
            spawn_interval: Duration::ZERO,
            duration: Some(Duration::from_secs(5)),
        };
        let params = WhepLoadParams {
            whep_url: format!("http://{addr}/whep/missing"),
            token: None,
            ice_servers: Vec::new(),
            ice_addrs: api::webrtc::IceClientAddrs::loopback_udp(),
            verify_window: None,
            control_channel: false,
        };
        let (stats, verify) = collect(&config, params, CancellationToken::new())
            .await
            .unwrap();
        server.abort();
        let _ = server.await;

        assert!(verify.is_none());
        assert_eq!(stats.sessions_total, 2);
        assert_eq!(stats.sessions_failed, 2);
        assert_eq!(stats.sessions_peer_created, Some(2));
        assert_eq!(stats.sessions_sdp_exchanged, Some(0));
        assert_eq!(stats.sessions_ice_connected, Some(0));
        assert_eq!(stats.sessions_first_packet, Some(0));
    }
}
